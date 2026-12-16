//! JSON payload and metadata shared by the cache and HTTP response encoder.

use axum::http::HeaderValue;
use bytes::Bytes;

#[derive(Clone)]
pub struct CachedJson {
    pub bytes: Bytes,
    pub encoding: CachedJsonEncoding,
    /// The cache epoch these bytes belong to: set only when they were read
    /// from, or accepted into, the epoch-keyed cache while the event was
    /// clean. `None` for dirty bypasses, cache errors and uncacheable sizes.
    pub epoch: Option<i64>,
    /// Where the value's sub-value of interest lies, for callers that
    /// asked the cache to locate it (see [`crate::api::cache::ApiCache::get_or_fetch_static_json_located`]).
    pub span: ByteSpan,
    /// The strong ETag of `bytes`, digested once when a precompressed
    /// (gzip) value was produced or admitted to L1, so the web cache-header
    /// layer needn't hash the body per request.
    pub etag: Option<HeaderValue>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CachedJsonEncoding {
    Identity,
    Gzip,
}

/// A byte range inside a cached JSON value, located once when the value
/// entered L1 so hot hits slice instead of scanning the payload.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ByteSpan {
    /// Not located: the value came through a path without a locator.
    #[default]
    Unknown,
    /// The value is well-formed but has no such sub-value.
    Absent,
    /// `bytes[start..end]`.
    Range { start: usize, end: usize },
}

impl CachedJson {
    pub(crate) fn matching_epoch(mut self, epoch: Option<i64>) -> Self {
        self.epoch = self.epoch.filter(|served| Some(*served) == epoch);
        self
    }

    pub(crate) fn into_identity_bytes(self) -> Option<Bytes> {
        (self.encoding == CachedJsonEncoding::Identity).then_some(self.bytes)
    }

    pub fn identity(bytes: Bytes) -> Self {
        Self {
            bytes,
            encoding: CachedJsonEncoding::Identity,
            epoch: None,
            span: ByteSpan::Unknown,
            etag: None,
        }
    }

    pub(super) fn gzip(bytes: Bytes) -> Self {
        Self {
            bytes,
            encoding: CachedJsonEncoding::Gzip,
            epoch: None,
            span: ByteSpan::Unknown,
            etag: None,
        }
    }

    pub(crate) fn at_epoch(mut self, epoch: Option<i64>) -> Self {
        self.epoch = epoch;
        self
    }

    pub(super) fn with_span(mut self, span: ByteSpan) -> Self {
        self.span = span;
        self
    }

    pub(super) fn with_etag(mut self, etag: Option<HeaderValue>) -> Self {
        self.etag = etag;
        self
    }
}
