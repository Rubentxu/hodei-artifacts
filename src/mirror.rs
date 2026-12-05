//! The mirror of an upstream MCP registry (HSP-380).
//!
//! The plane of the mirror is the **configured** upstream it reads and the
//! **egress client** that reads it. Both are what make the AC#3 structural
//! rather than a rule somebody has to remember:
//!
//! - the destination is the **base of the configured upstream**, never an
//!   address that comes with a descriptor;
//! - the path that is asked for has to fall **within a scope** of that
//!   upstream, and the scopes are the operator's;
//! - the destination is judged by the **egress policy of the deployment**,
//!   because the client is the same one the proxy uses: a host that is not
//!   in the allow-list is never contacted, whatever the descriptor says.

use std::time::Duration;

use chrono::{DateTime, Utc};
use hodei_catalog::UpstreamConfig;
use url::Url;

use crate::proxy::fetch::ProxyFetcher;

/// The path of the listing of the upstream, in the dialect of the contract.
///
/// It is the path of the **dialect**, not a destination: the destination is
/// the base of the configured upstream, and the scopes of that upstream say
/// whether this path may be asked for at all.
pub const LISTING_PATH: &str = "v0.1/servers";

/// Why the mirror cannot ask the upstream what it wants to ask.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MirrorError {
    /// The path of the listing is not within the scopes of the upstream.
    #[error("the path of the listing is outside the scopes of the upstream")]
    OutOfScope,
    /// The upstream could not be read.
    #[error("the upstream could not be read: {0}")]
    Upstream(String),
}

/// The plane of the mirror.
#[derive(Clone)]
pub struct MirrorPlane {
    /// The upstream the mirror reads from.
    pub upstream: UpstreamConfig,
    /// How long a synced descriptor stays fresh.
    pub ttl: Duration,
    /// The maximum number of pages one run reads.
    pub max_pages: usize,
    /// The number of records a page brings.
    pub page_limit: usize,
    /// The egress client: the same one the proxy uses, and therefore the
    /// same egress policy.
    pub fetcher: ProxyFetcher,
}

impl std::fmt::Debug for MirrorPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorPlane")
            .field("upstream", &self.upstream.id)
            .field("ttl", &self.ttl)
            .field("max_pages", &self.max_pages)
            .field("page_limit", &self.page_limit)
            .field("fetcher", &self.fetcher)
            .finish_non_exhaustive()
    }
}

impl MirrorPlane {
    /// The plane of a configured mirror.
    pub fn new(
        upstream: UpstreamConfig,
        ttl: Duration,
        max_pages: usize,
        page_limit: usize,
        fetcher: ProxyFetcher,
    ) -> Self {
        Self {
            upstream,
            ttl,
            max_pages,
            page_limit,
            fetcher,
        }
    }

    /// The URL of the listing, with the filters of the run.
    ///
    /// The **cursor** is the upstream's own and it is opaque: it is re-sent
    /// as it was received, and it is never built here. The `updated_since`
    /// is the watermark, and it is sent only when there is one: the
    /// upstream's `updated_since` implies `include_deleted`, and that is
    /// what makes a retirement visible instead of lost.
    pub fn the_listing(
        &self,
        cursor: Option<&str>,
        updated_since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Url, MirrorError> {
        let mut url = self
            .upstream
            .target(LISTING_PATH)
            .ok_or(MirrorError::OutOfScope)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", &limit.to_string());
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
            if let Some(since) = updated_since {
                query.append_pair("updated_since", &since.to_rfc3339());
            }
        }
        Ok(url)
    }

    /// Whether the deployment can reach the upstream right now.
    pub fn is_offline(&self) -> bool {
        self.fetcher.is_offline()
    }
}
