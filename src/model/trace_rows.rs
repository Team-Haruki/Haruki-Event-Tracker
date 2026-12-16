//! Typed and cached JSON row arrays for leaderboard details.
use super::ranking::RecordedRankData;
use serde::{Deserialize, Serialize};

/// The trace rows of a web detail response. A cached trace is spliced in as
/// its raw `rankData` JSON array (`Raw`), so serving a detail never decodes
/// and re-encodes thousands of rows per request; `Rows` holds typed rows.
///
/// `Raw` serializes verbatim only through sonic-rs (the service's JSON
/// encoder), which is asked to emit the text as a raw value the same way
/// its own `LazyValue` is; other serializers would see a one-field struct.
#[derive(Debug, Clone)]
pub enum TraceRows {
    Rows(Vec<RecordedRankData>),
    Raw {
        /// The array's JSON text.
        text: sonic_rs::FastStr,
    },
}

/// sonic-rs's marker for "write this string as raw JSON" (its
/// `LazyValue` serializes through the same struct name and field). The
/// splice tests pin it: a rename would show up as a quoted string.
const SONIC_RAW_VALUE_TOKEN: &str = "$sonic_rs::LazyValue";

impl Default for TraceRows {
    fn default() -> Self {
        Self::Rows(Vec::new())
    }
}

impl From<Vec<RecordedRankData>> for TraceRows {
    fn from(rows: Vec<RecordedRankData>) -> Self {
        Self::Rows(rows)
    }
}

impl TraceRows {
    /// Borrows the `rankData` array of a cached trace response without
    /// decoding its rows, scanning the document to find it. A response
    /// without `rankData` has no rows.
    pub fn from_trace_json(json: &bytes::Bytes) -> sonic_rs::Result<Self> {
        let value = match sonic_rs::get_from_bytes(json, ["rankData"]) {
            Ok(value) => value,
            Err(err) if err.is_not_found() => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        if !sonic_rs::JsonValueTrait::is_array(&value) {
            return Err(<sonic_rs::Error as serde::de::Error>::custom(
                "rankData is not an array",
            ));
        }
        Ok(Self::Raw {
            text: value.as_raw_faststr(),
        })
    }

    /// Like [`Self::from_trace_json`] with the array's byte range already
    /// known (see `SubjectTraceResponseSchema::rank_data_range`): the
    /// array is sliced out of `json` without a scan, sharing its buffer.
    /// `None` means the response has no rows. A range that doesn't frame an
    /// array in these bytes falls back to scanning.
    pub fn from_trace_json_range(
        json: &bytes::Bytes,
        range: Option<std::ops::Range<usize>>,
    ) -> sonic_rs::Result<Self> {
        let Some(range) = range else {
            return Ok(Self::default());
        };
        let framed = range.start < range.end
            && range.end <= json.len()
            && json[range.start] == b'['
            && json[range.end - 1] == b']';
        if !framed {
            tracing::warn!(
                ?range,
                len = json.len(),
                "cached trace range does not frame an array"
            );
            return Self::from_trace_json(json);
        }
        match sonic_rs::FastStr::from_bytes(json.slice(range)) {
            Ok(text) => Ok(Self::Raw { text }),
            Err(err) => {
                tracing::warn!(%err, "cached trace range is not UTF-8");
                Self::from_trace_json(json)
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Rows(rows) => rows.is_empty(),
            Self::Raw { text } => text
                .strip_prefix('[')
                .is_some_and(|rest| rest.trim_start().starts_with(']')),
        }
    }

    /// The rows, decoding a raw array (O(rows); not for the hot path).
    pub fn to_rows(&self) -> sonic_rs::Result<std::borrow::Cow<'_, [RecordedRankData]>> {
        match self {
            Self::Rows(rows) => Ok(std::borrow::Cow::Borrowed(rows)),
            Self::Raw { text } => sonic_rs::from_str(text).map(std::borrow::Cow::Owned),
        }
    }

    /// Decoded rows for assertions.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<RecordedRankData> {
        self.to_rows().expect("trace rows decode").into_owned()
    }

    /// Mutable typed rows, decoding a raw array in place first.
    pub fn rows_mut(&mut self) -> sonic_rs::Result<&mut Vec<RecordedRankData>> {
        if let Self::Raw { text } = self {
            *self = Self::Rows(sonic_rs::from_str(text)?);
        }
        match self {
            Self::Rows(rows) => Ok(rows),
            Self::Raw { .. } => unreachable!("raw rows were just decoded"),
        }
    }
}

impl Serialize for TraceRows {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Rows(rows) => rows.serialize(serializer),
            Self::Raw { text } => serialize_raw(text, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for TraceRows {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Vec::<RecordedRankData>::deserialize(deserializer).map(Self::Rows)
    }
}

pub(super) fn serialize_raw<S: serde::Serializer>(
    text: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;
    let mut raw = serializer.serialize_struct(SONIC_RAW_VALUE_TOKEN, 1)?;
    raw.serialize_field(SONIC_RAW_VALUE_TOKEN, text)?;
    raw.end()
}
