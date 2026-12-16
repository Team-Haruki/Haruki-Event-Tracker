//! Keep the existing FromQueryResult impls on public rank types. SQL column
//! names and SeaORM's handling of nulls are confined to this adapter.
use crate::model::ranking::{
    RankingLineScoreSchema, RecordedRankingSchema, RecordedWorldBloomRankingSchema,
};
use sea_orm::{DbErr, FromQueryResult, QueryResult, TryGetError};

macro_rules! projection {
    ($target:ty { $($field:ident: $ty:ty),+ $(,)? }) => {
        impl FromQueryResult for $target {
            fn from_query_result(row: &QueryResult, pre: &str) -> Result<Self, DbErr> {
                Ok(Self::from_query_result_nullable(row, pre)?)
            }
            fn from_query_result_nullable(row: &QueryResult, pre: &str) -> Result<Self, TryGetError> {
                #[derive(FromQueryResult)]
                struct Row { $($field: $ty),+ }

                let Row { $($field),+ } = Row::from_query_result_nullable(row, pre)?;
                Ok(Self { $($field),+ })
            }
        }
    };
}

projection!(RecordedRankingSchema {
    timestamp: i64,
    user_id: String,
    score: i64,
    rank: i64,
});
projection!(RecordedWorldBloomRankingSchema {
    timestamp: i64,
    user_id: String,
    score: i64,
    rank: i64,
    character_id: Option<i64>,
});
projection!(RankingLineScoreSchema {
    rank: i64,
    score: i64,
    timestamp: i64,
});
