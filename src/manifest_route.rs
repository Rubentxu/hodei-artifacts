//! The per-fragment route of the serving path.
//!
//! The strict reader verifies the WHOLE artifact before it serves a byte
//! of it, and it pays for that with a private spool whose size is the
//! size of the artifact: an artifact of two gigabytes needs two
//! gigabytes of temporary disk, or an explicit refusal. This module is
//! the opt-in that removes that payment for the deployments that have
//! such artifacts: when the evidence of a content is registered in the
//! deployment's authority, the content is served from its VERIFIED
//! BLOCKS, one block at a time, with no spool at all.
//!
//! # What the route decides
//!
//! - **Not applicable**: the route is off, the content is below the
//!   declared floor, the deployment has no authority for the evidence,
//!   or the evidence is absent or obsolete. The content then takes the
//!   strict route, which verifies it whole and refuses it when it does
//!   not fit the declared spool ceiling. That refusal is the strict
//!   route's own verdict, and it is never a degraded read.
//! - **Served from the evidence**: the evidence is authenticated against
//!   the authority's registration and bound to the digest and length the
//!   catalog declares. The blocks are then verified, one at a time, and
//!   each one is complete before it is served.
//! - **Refused**: the evidence does not check, the binding names
//!   another content, the authority could not answer, or a block does
//!   not match the table. The answer is a refusal, never a fallback:
//!   doubt never serves.
//!
//! # What the route does not change
//!
//! The identity of the content. The evidence is anchored to the full
//! SHA-256 digest, the catalog's digest is the one the client sees, and
//! the manifest adds no bytes to the content and removes none.

use std::sync::Arc;

use hodei_evidence::ContentDigest;
use hodei_hub::integrity_manifest::IntegrityManifestError;
use hodei_hub::verified_manifest::VerifiedManifestSource;

use crate::app_state::AppState;
use crate::resolution::ResolutionError;

/// The opt-in of the route, as the deployment declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManifestRoute {
    /// Whether the route is in force.
    pub enabled: bool,
    /// The size of one block of the evidence, in bytes.
    pub block_bytes: u64,
    /// The smallest content the route takes, in bytes.
    pub min_bytes: u64,
}

impl ManifestRoute {
    /// The route of a deployment that declared nothing: the strict route
    /// only.
    pub(crate) const fn off() -> Self {
        Self {
            enabled: false,
            block_bytes: 4 * 1024 * 1024,
            min_bytes: 1024 * 1024,
        }
    }

    /// The route the deployment declared.
    pub(crate) fn of(config: &crate::config::ManifestRouteConfig) -> Self {
        Self {
            enabled: config.enabled,
            block_bytes: config.block_bytes,
            min_bytes: config.min_bytes,
        }
    }
}

/// What the route decided for one content.
pub(crate) enum TheRoute {
    /// The route does not serve this content: the strict route does.
    NotApplicable,
    /// The evidence is authentic: the content is served from its
    /// verified blocks.
    Source(VerifiedManifestSource),
}

/// The route's decision for a content.
///
/// The order is the contract: the opt-in first, then the floor, then
/// the authority, and only then the evidence. An absent or obsolete
/// registration is the conservative strict route's signal; every other
/// failure is a refusal.
pub(crate) async fn the_route(
    state: &AppState,
    digest: &ContentDigest,
    length: u64,
) -> Result<TheRoute, ResolutionError> {
    let route = state.manifest_route;
    if !route.enabled || length < route.min_bytes {
        return Ok(TheRoute::NotApplicable);
    }
    let Some(authority) = state.manifest_authority.as_ref() else {
        // A deployment without an authority for the evidence keeps the
        // strict route: there is nothing to authenticate the table
        // against, and a table that cannot authenticate itself is not
        // evidence.
        return Ok(TheRoute::NotApplicable);
    };
    let store = crate::resolution::the_content_store(state)?;
    match VerifiedManifestSource::open(Arc::clone(store), authority.as_ref(), digest, length).await {
        Ok(source) => Ok(TheRoute::Source(source)),
        // Absent or obsolete evidence: the conservative strict route,
        // which verifies the whole artifact and refuses it when it does
        // not fit the declared spool ceiling.
        Err(IntegrityManifestError::Absent) | Err(IntegrityManifestError::Stale { .. }) => {
            Ok(TheRoute::NotApplicable)
        }
        Err(other) => Err(the_refusal(other)),
    }
}

/// The refusal of the route: the evidence did not check, and the answer
/// is the refusal -- never a fallback to an unverified read.
pub(crate) fn the_refusal(error: IntegrityManifestError) -> ResolutionError {
    match error {
        // The evidence is manipulated, foreign, or its block does not
        // check: the content is not what it is named by.
        IntegrityManifestError::Corrupted(_)
        | IntegrityManifestError::BindingMismatch { .. }
        | IntegrityManifestError::BlockCorrupted { .. }
        | IntegrityManifestError::Unauthenticated { .. } => ResolutionError::Untrustworthy(
            "the integrity evidence of the content does not match the digest it is named by",
        ),
        // The authority could not answer, and the store refused the read:
        // the route cannot say whether the evidence is there.
        IntegrityManifestError::Authority(_) | IntegrityManifestError::Store(_) => {
            ResolutionError::Unavailable
        }
        // Absent and obsolete are the strict route's signal, and the
        // caller has already taken them.
        IntegrityManifestError::Absent | IntegrityManifestError::Stale { .. } => {
            ResolutionError::Unavailable
        }
    }
}
