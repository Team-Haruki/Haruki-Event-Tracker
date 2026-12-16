//! Rank observations shared by queries and the row and column encoders.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedRankingSchema {
    pub timestamp: i64,
    pub user_id: String,
    pub score: i64,
    pub rank: i64,
}

/// World Bloom adds a character to the same flat wire representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedWorldBloomRankingSchema {
    pub timestamp: i64,
    pub user_id: String,
    pub score: i64,
    pub rank: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub character_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum RecordedRankData {
    Normal(RecordedRankingSchema),
    WorldBloom(RecordedWorldBloomRankingSchema),
}

/// Decodes each row once into the superset shape and picks the variant by
/// `characterId`. Untagged deserialization buffered every row into an
/// intermediate tree first (slow and allocation-heavy on large cached traces)
/// and, because `Normal` accepts unknown fields, decoded World Bloom rows as
/// `Normal`, dropping `characterId` from every cached World Bloom trace.
impl<'de> Deserialize<'de> for RecordedRankData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let row = RecordedWorldBloomRankingSchema::deserialize(deserializer)?;
        Ok(match row.character_id {
            Some(_) => RecordedRankData::WorldBloom(row),
            None => RecordedRankData::Normal(RecordedRankingSchema {
                timestamp: row.timestamp,
                user_id: row.user_id,
                score: row.score,
                rank: row.rank,
            }),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RankingLineScoreSchema {
    pub rank: i64,
    pub score: i64,
    pub timestamp: i64,
}
