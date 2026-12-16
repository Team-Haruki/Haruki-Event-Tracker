use super::response_cache::cached;
use crate::api::error::ApiError;
use crate::api::extract::{ApiAudience, prepare_audience_user_id_mode, resolve_region_engine};
use crate::api::state::QueryState;
use crate::db::query::web::{WebUserSearchFilter, search_users};
use crate::model::api::WebUserSearchPageSchema;
use crate::privacy::sha256_hex;
use bytes::Bytes;

// Player profiles are event-wide, including when reached from a chapter.
pub(in crate::api) async fn users(
    state: &QueryState,
    server: &str,
    event_id: i64,
    filter: WebUserSearchFilter,
) -> Result<Bytes, ApiError> {
    let (region, engine) = resolve_region_engine(state, server)?;
    let suffix = format!("web:users:{}", filter.cache_key());
    let fetch = async {
        let _permit = state.query_limiter().try_acquire_user_search()?;
        let mode =
            prepare_audience_user_id_mode(state, &engine, region, event_id, ApiAudience::Web)
                .await?;
        let (items, cursor) = search_users(&engine, event_id, &filter, mode).await?;
        Ok(WebUserSearchPageSchema {
            items,
            next_cursor: cursor.map(|cursor| cursor.to_string()),
        })
    };
    cached(state, server, event_id, suffix, fetch).await
}

impl WebUserSearchFilter {
    fn cache_key(&self) -> String {
        let filters = format!(
            "unique={:?}:name={:?}:word={:?}:card={:?}:level={:?}:mr={:?}:status={:?}:image={:?}:team={:?}:cursor={:?}:limit={}",
            self.unique_id,
            self.name,
            self.profile_word,
            self.card_id,
            self.card_level,
            self.card_master_rank,
            self.card_special_training_status,
            self.card_default_image,
            self.cheerful_team_id,
            self.cursor,
            self.limit
        );
        sha256_hex(&filters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_cache_keys_hide_text_and_distinguish_pages() {
        let mut filter = WebUserSearchFilter {
            unique_id: Some("123456789".into()),
            name: Some("player-name".into()),
            profile_word: Some("player-profile".into()),
            card_id: None,
            card_level: None,
            card_master_rank: None,
            card_special_training_status: None,
            card_default_image: None,
            cheerful_team_id: None,
            cursor: None,
            limit: 10,
        };
        let first = filter.cache_key();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!first.contains("123456789"));
        filter.cursor = Some(20);
        assert_ne!(first, filter.cache_key());
        filter.cursor = None;
        filter.name = Some("other-player".into());
        assert_ne!(first, filter.cache_key());
    }
}
