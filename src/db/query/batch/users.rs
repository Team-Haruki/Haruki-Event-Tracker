use super::INSERT_CHUNK;
use crate::db::engine::DatabaseEngine;
use crate::db::entity::event_users;
use crate::db::table_name::{TableKind, intern};
use crate::model::enums::SekaiServerRegion;
use crate::model::tracker::PlayerEventRankingRecordSchema;
use crate::privacy::UidAnonymizer;
use sea_orm::sea_query::{Alias, Expr, OnConflict, Query};
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, ExprTrait};
use std::collections::HashMap;

/// What the writer knows a user's stored dimension row to hold: the values
/// it last read back or wrote. `unique_id` is only meaningful while
/// anonymization is on (it is what the row carries, `None` otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMemoEntry {
    pub user_id_key: i64,
    pub name: String,
    pub cheerful_team_id: Option<i64>,
    pub unique_id: Option<String>,
    pub profile_hash: Option<i64>,
}

/// `uid -> stored dimension row` memo, one per tracked event, owned by the
/// tracker and fed by every committed flush. Correct because this writer is
/// the only process that writes the event's `users` table: an entry only
/// ever reflects a row this process read or wrote, and it advances only
/// after the transaction that wrote it committed. A stale or missing entry
/// costs one extra read-back/upsert, never a wrong key: a fresh process
/// starts empty and warms up on its first flushes.
///
/// Salt rotation or a rename shows up as a mismatch against the entry
/// (`unique_id`, `name`) and re-writes the row, exactly like the read-back
/// did. Recreating an event's tables under a live writer is not supported
/// (the memo would hand out keys the new table never allocated).
#[derive(Debug, Default)]
pub struct UserMemo {
    entries: HashMap<i64, UserMemoEntry>,
}

impl UserMemo {
    pub fn user_id_key(&self, uid: i64) -> Option<i64> {
        self.entries.get(&uid).map(|e| e.user_id_key)
    }

    pub fn get(&self, uid: i64) -> Option<&UserMemoEntry> {
        self.entries.get(&uid)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert(&mut self, uid: i64, entry: UserMemoEntry) {
        self.entries.insert(uid, entry);
    }

    /// The memoized key for `uid` when the stored row already carries
    /// `info`'s dimension values, so the flush can skip the user entirely.
    pub(crate) fn current_key(&self, uid: i64, info: &UserDimRow) -> Option<i64> {
        self.entries
            .get(&uid)
            .filter(|entry| !user_row_changed(entry, info))
            .map(|entry| entry.user_id_key)
    }

    pub(super) fn absorb(&mut self, learned: Vec<(i64, UserMemoEntry)>) {
        self.entries.extend(learned);
    }
}

type DirtyUser = (i64, Option<i64>);

/// Keys and learned rows of one users-table resolution.
pub(super) struct ResolvedUsers {
    pub(super) keys: HashMap<i64, i64>,
    pub(super) learned: Vec<(i64, UserMemoEntry)>,
}

/// One user's dimension values as the writer stores them: profile columns
/// already serialized, `unique_id` already salted, and the profile digest
/// computed once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDimRow {
    pub name: String,
    pub cheerful_team_id: Option<i64>,
    pub unique_id: Option<String>,
    pub card_id: Option<i64>,
    pub card_level: Option<i64>,
    pub card_master_rank: Option<i64>,
    pub card_special_training_status: Option<String>,
    pub card_default_image: Option<String>,
    pub profile_word: Option<String>,
    pub profile_honors_json: Option<String>,
    pub honor_missions_json: Option<String>,
    pub player_frames_json: Option<String>,
    pub profile_hash: i64,
}

impl UserDimRow {
    pub fn from_record(
        server: SekaiServerRegion,
        event_id: i64,
        anonymizer: &UidAnonymizer,
        r: &PlayerEventRankingRecordSchema,
    ) -> Self {
        let card = r.profile.card.as_ref();
        let mut row = Self {
            name: r.name.clone(),
            cheerful_team_id: r.cheerful_team_id,
            unique_id: anonymizer
                .is_enabled()
                .then(|| anonymizer.public_user_id(server, event_id, &r.user_id)),
            card_id: card.and_then(|c| c.card_id),
            card_level: card.and_then(|c| c.level),
            card_master_rank: card.and_then(|c| c.master_rank),
            card_special_training_status: card.and_then(|c| c.special_training_status.clone()),
            card_default_image: card.and_then(|c| c.default_image.clone()),
            profile_word: r.profile.profile_word.clone(),
            profile_honors_json: json_array_or_none(&r.profile.profile_honors),
            honor_missions_json: json_array_or_none(&r.profile.honor_missions),
            player_frames_json: json_array_or_none(&r.profile.player_frames),
            profile_hash: 0,
        };
        row.profile_hash = profile_hash(&row);
        row
    }
}

fn json_array_or_none<T>(values: &[T]) -> Option<String>
where
    T: serde::Serialize,
{
    if values.is_empty() {
        None
    } else {
        sonic_rs::to_string(values).ok()
    }
}

/// Deterministic digest of the profile columns, stored in `profile_hash` so
/// change detection never reads the JSON blobs back. SHA-256-based (not the
/// std hasher) because the value is persisted: it must stay stable across
/// process restarts and toolchain upgrades. A hash mismatch merely re-writes
/// the row, so rows predating the column (NULL) converge on first sight.
fn profile_hash(u: &UserDimRow) -> i64 {
    use sha2::{Digest, Sha256};
    fn int(h: &mut Sha256, v: Option<i64>) {
        match v {
            Some(v) => {
                h.update([1]);
                h.update(v.to_le_bytes());
            }
            None => h.update([0]),
        }
    }
    fn text(h: &mut Sha256, v: Option<&str>) {
        match v {
            Some(v) => {
                h.update([1]);
                h.update((v.len() as u64).to_le_bytes());
                h.update(v.as_bytes());
            }
            None => h.update([0]),
        }
    }
    let mut h = Sha256::new();
    int(&mut h, u.card_id);
    int(&mut h, u.card_level);
    int(&mut h, u.card_master_rank);
    text(&mut h, u.card_special_training_status.as_deref());
    text(&mut h, u.card_default_image.as_deref());
    text(&mut h, u.profile_word.as_deref());
    text(&mut h, u.profile_honors_json.as_deref());
    text(&mut h, u.honor_missions_json.as_deref());
    text(&mut h, u.player_frames_json.as_deref());
    let digest = h.finalize();
    i64::from_le_bytes(digest[..8].try_into().expect("digest is 32 bytes"))
}

/// Look up `user_id_key` per uid, inserting a new row when missing.
/// Refreshes stored dimension columns when the upstream payload disagrees
/// with the stored row — matches Go's `Save` semantics. Known users
/// reuse their key unless a changed profile needs the stored team.
/// Changed and missing rows go
/// through one chunked multi-row upsert instead of per-user round trips.
/// A stored `cheerful_team_id` is never overwritten with NULL (resolved in
/// Rust before the upsert, so no dialect-specific COALESCE).
pub(super) async fn batch_get_or_create_user_id_keys<C: ConnectionTrait>(
    conn: &C,
    backend: DatabaseBackend,
    table_name: &str,
    users: &HashMap<i64, &UserDimRow>,
    memo: &UserMemo,
) -> Result<ResolvedUsers, DbErr> {
    let use_unique_ids = users.values().any(|u| u.unique_id.is_some());
    let mut keys = HashMap::with_capacity(users.len());
    let mut probe = Vec::with_capacity(users.len());
    let mut dirty: Vec<DirtyUser> = Vec::new();
    for (&uid, info) in users {
        match memo.get(uid) {
            Some(entry) if !user_row_changed(entry, info) => {
                keys.insert(uid, entry.user_id_key);
            }
            Some(entry) if info.cheerful_team_id.is_some() => {
                keys.insert(uid, entry.user_id_key);
                dirty.push((uid, info.cheerful_team_id));
            }
            _ => probe.push(uid),
        }
    }
    let mut learned = Vec::with_capacity(probe.len() + dirty.len());
    for chunk in probe.chunks(INSERT_CHUNK) {
        let sel = select_user_rows(table_name, chunk, use_unique_ids);
        for row in conn.query_all_raw(backend.build(&sel)).await? {
            let raw: String = row.try_get_by_index(0)?;
            let Ok(uid) = raw.parse::<i64>() else {
                continue;
            };
            let Some(info) = users.get(&uid) else {
                continue;
            };
            let entry = UserMemoEntry {
                user_id_key: row.try_get_by_index(1)?,
                name: row.try_get_by_index(2)?,
                unique_id: row.try_get_by_index(3)?,
                cheerful_team_id: row.try_get_by_index(4)?,
                profile_hash: row.try_get_by_index(5)?,
            };
            keys.insert(uid, entry.user_id_key);
            if user_row_changed(&entry, info) {
                dirty.push((uid, info.cheerful_team_id.or(entry.cheerful_team_id)));
            } else {
                learned.push((uid, entry));
            }
        }
    }

    let missing: Vec<i64> = probe
        .into_iter()
        .filter(|uid| !keys.contains_key(uid))
        .collect();
    let mut upserts = dirty;
    upserts.extend(
        missing
            .iter()
            .map(|&uid| (uid, users[&uid].cheerful_team_id)),
    );
    upsert_user_rows(conn, table_name, users, &upserts, use_unique_ids, &mut keys).await?;
    if backend != DatabaseBackend::Sqlite {
        load_missing_user_keys(conn, backend, table_name, &missing, &mut keys).await?;
    }
    if keys.len() != users.len() {
        return Err(DbErr::Custom(format!(
            "inserted user_id_key rows vanished ({} of {} resolved)",
            keys.len(),
            users.len()
        )));
    }
    for (uid, cheerful_team_id) in upserts {
        let info = users[&uid];
        learned.push((
            uid,
            UserMemoEntry {
                user_id_key: keys[&uid],
                name: info.name.clone(),
                cheerful_team_id,
                unique_id: use_unique_ids.then(|| info.unique_id.clone()).flatten(),
                profile_hash: Some(info.profile_hash),
            },
        ));
    }
    Ok(ResolvedUsers { keys, learned })
}

/// Whether the stored row (as memoized or read back) differs from the
/// incoming values. An incoming `cheerful_team_id` of NULL never counts
/// as a change; `unique_id` is compared only while anonymization is on.
fn user_row_changed(entry: &UserMemoEntry, info: &UserDimRow) -> bool {
    let cheerful_changed = match (entry.cheerful_team_id, info.cheerful_team_id) {
        (_, None) => false,
        (Some(stored), Some(new)) => stored != new,
        (None, Some(_)) => true,
    };
    entry.name != info.name
        || cheerful_changed
        || info.unique_id.is_some() && entry.unique_id != info.unique_id
        || entry.profile_hash != Some(info.profile_hash)
}

async fn upsert_user_rows<C: ConnectionTrait>(
    conn: &C,
    table_name: &str,
    users: &HashMap<i64, &UserDimRow>,
    upserts: &[DirtyUser],
    use_unique_ids: bool,
    keys: &mut HashMap<i64, i64>,
) -> Result<(), DbErr> {
    for chunk in upserts.chunks(INSERT_CHUNK) {
        let mut ins = Query::insert();
        ins.into_table(Alias::new(table_name));
        let mut columns = user_upsert_columns();
        if use_unique_ids {
            columns.push(event_users::Column::UniqueId);
        }
        ins.columns(columns.clone());
        for &(uid, cheerful_team_id) in chunk {
            let info = users[&uid];
            let mut values = user_upsert_values(&uid.to_string(), cheerful_team_id, info);
            if use_unique_ids {
                values.push(info.unique_id.clone().into());
            }
            ins.values_panic(values);
        }
        let mut conflict = OnConflict::column(event_users::Column::UserId);
        conflict.update_columns(columns.into_iter().skip(1));
        ins.on_conflict(conflict);
        if conn.get_database_backend() == DatabaseBackend::Sqlite
            && chunk.iter().any(|(uid, _)| !keys.contains_key(uid))
        {
            ins.returning(
                Query::returning()
                    .columns([event_users::Column::UserId, event_users::Column::UserIdKey]),
            );
            read_user_keys(conn.query_all(&ins).await?, keys)?;
        } else {
            conn.execute(&ins).await?;
        }
    }
    Ok(())
}

fn user_upsert_columns() -> Vec<event_users::Column> {
    vec![
        event_users::Column::UserId,
        event_users::Column::Name,
        event_users::Column::CheerfulTeamId,
        event_users::Column::CardId,
        event_users::Column::CardLevel,
        event_users::Column::CardMasterRank,
        event_users::Column::CardSpecialTrainingStatus,
        event_users::Column::CardDefaultImage,
        event_users::Column::ProfileWord,
        event_users::Column::ProfileHonorsJson,
        event_users::Column::HonorMissionsJson,
        event_users::Column::PlayerFramesJson,
        event_users::Column::ProfileHash,
    ]
}

fn user_upsert_values(
    user_id: &str,
    cheerful_team_id: Option<i64>,
    info: &UserDimRow,
) -> Vec<Expr> {
    vec![
        user_id.into(),
        info.name.clone().into(),
        cheerful_team_id.into(),
        info.card_id.into(),
        info.card_level.into(),
        info.card_master_rank.into(),
        info.card_special_training_status.clone().into(),
        info.card_default_image.clone().into(),
        info.profile_word.clone().into(),
        info.profile_honors_json.clone().into(),
        info.honor_missions_json.clone().into(),
        info.player_frames_json.clone().into(),
        info.profile_hash.into(),
    ]
}

async fn load_missing_user_keys<C: ConnectionTrait>(
    conn: &C,
    backend: DatabaseBackend,
    table_name: &str,
    missing: &[i64],
    out: &mut HashMap<i64, i64>,
) -> Result<(), DbErr> {
    for chunk in missing.chunks(INSERT_CHUNK) {
        let sel = Query::select()
            .expr_as(
                Expr::col(event_users::Column::UserId),
                Alias::new("user_id"),
            )
            .expr_as(
                Expr::col(event_users::Column::UserIdKey),
                Alias::new("user_id_key"),
            )
            .from(Alias::new(table_name))
            .and_where(
                Expr::col(event_users::Column::UserId).is_in(chunk.iter().map(i64::to_string)),
            )
            .to_owned();
        read_user_keys(conn.query_all_raw(backend.build(&sel)).await?, out)?;
    }
    Ok(())
}

fn read_user_keys(
    rows: Vec<sea_orm::QueryResult>,
    out: &mut HashMap<i64, i64>,
) -> Result<(), DbErr> {
    for row in rows {
        let raw: String = row.try_get_by_index(0)?;
        if let Ok(uid) = raw.parse::<i64>() {
            out.insert(uid, row.try_get_by_index(1)?);
        }
    }
    Ok(())
}

/// Fixed projection in the order consumed by the writer. No profile blobs.
fn select_user_rows(
    table_name: &str,
    user_ids: &[i64],
    use_unique_ids: bool,
) -> sea_orm::sea_query::SelectStatement {
    use event_users::Column;
    let mut sel = Query::select();
    sel.columns([Column::UserId, Column::UserIdKey, Column::Name]);
    if use_unique_ids {
        sel.column(Column::UniqueId);
    } else {
        sel.expr(Expr::val(Option::<String>::None));
    }
    sel.columns([Column::CheerfulTeamId, Column::ProfileHash])
        .from(Alias::new(table_name))
        .and_where(Expr::col(Column::UserId).is_in(user_ids.iter().map(i64::to_string)));
    sel
}

pub(super) fn parse_uid(user_id: &str) -> Result<i64, DbErr> {
    user_id
        .parse()
        .map_err(|_| DbErr::Custom("user_id is not a numeric id".into()))
}

pub(super) fn collect_users<'a, I>(
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    records: I,
) -> Result<HashMap<i64, UserDimRow>, DbErr>
where
    I: Iterator<Item = &'a PlayerEventRankingRecordSchema>,
{
    // A coalesced flush carries several samples of one user; the dimension
    // row must reflect the newest one (a rename mid-window, a card swap).
    // Latest timestamp wins, ties go to the later occurrence — the main and
    // World Bloom buffers are chained, so plain iteration order is not
    // sample order.
    let mut latest: HashMap<i64, &PlayerEventRankingRecordSchema> =
        HashMap::with_capacity(records.size_hint().0.min(INSERT_CHUNK));
    for r in records {
        latest
            .entry(parse_uid(&r.user_id)?)
            .and_modify(|cur| {
                if r.timestamp >= cur.timestamp {
                    *cur = r;
                }
            })
            .or_insert(r);
    }
    Ok(latest
        .into_iter()
        .map(|(uid, r)| {
            (
                uid,
                UserDimRow::from_record(server, event_id, anonymizer, r),
            )
        })
        .collect())
}

#[tracing::instrument(skip(engine, anonymizer, records, memo), fields(event_id, n = records.len()))]
pub async fn batch_upsert_event_users(
    engine: &DatabaseEngine,
    server: SekaiServerRegion,
    event_id: i64,
    anonymizer: &UidAnonymizer,
    records: &[PlayerEventRankingRecordSchema],
    memo: &mut UserMemo,
) -> Result<(), DbErr> {
    if records.is_empty() {
        return Ok(());
    }
    let backend = engine.backend();
    let users_tbl = intern(TableKind::EventUsers, event_id);
    let users = collect_users(server, event_id, anonymizer, records.iter())?;
    let users: HashMap<i64, &UserDimRow> = users.iter().map(|(&uid, u)| (uid, u)).collect();

    let resolved =
        batch_get_or_create_user_id_keys(engine.conn(), backend, users_tbl, &users, memo).await?;
    memo.absorb(resolved.learned);
    Ok(())
}
