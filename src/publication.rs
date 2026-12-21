//! Shared application publication seam for repository protocols (HSP-341).
//!
//! Protocol adapters (`npm`, `pypi`, and future write-enabled formats) share
//! three application-level invariants without universalizing protocol metadata:
//!
//! 1. **Single write gate ([`authorize_write`] / [`authorize_write_with`]):**
//!    evaluates Cedar authorization for [`crate::actions::upload_asset`]
//!    *before* checking [`hodei_catalog::RepositoryMode::accepts_client_writes`].
//!    A caller without permission always receives [`WriteGateError::Forbidden`]
//!    (403), even against a proxy or group repository, while an authorized
//!    caller writing to a non-writable mode receives
//!    [`WriteGateError::MethodNotAllowed`] (405).
//! 2. **Compile-time authorization witness ([`AuthorizedWrite`]):**
//!    `AuthorizedWrite` has private fields and can only be constructed inside
//!    this module after both Cedar and repository-mode checks succeed. Because
//!    the graph profile in [`crate::profile`] wires `DgraphCatalogStore` with
//!    `AllowAllAuthorizer` (delegating policy enforcement to the application
//!    edge), every write entry point in this seam requires `&AuthorizedWrite`
//!    and binds the exact `(VerifiedContext, RepositoryDescriptor)` pair that
//!    Cedar approved.
//! 3. **HTTP-independent optimistic publication ([`publish_immutable`],
//!    [`update_snapshot`], and [`publish_artifact_and_snapshot`]):**
//!    returns typed application outcomes and errors without importing `axum`
//!    or `http`. Each protocol adapter keeps its native metadata format, error
//!    dialect, headers, and serialization.
//! 4. **Atomic artifact-and-snapshot publication with idempotent recovery:**
//!    [`publish_artifact_and_snapshot`] reads the current snapshot, evaluates
//!    the protocol adapter's pure transform, persists the new snapshot bytes
//!    in CAS, and commits BOTH the immutable artifact and the updated snapshot
//!    in a single atomic catalog transaction (`CatalogWriter::publish_pair`)
//!    bound to the same [`AuthorizedWrite`] witness. Because neither asset is
//!    exposed before both preconditions hold, a failing or timed-out writer
//!    never leaves an uncommitted orphan asset and never executes a
//!    destructive rollback deletion that could race with a concurrent writer
//!    or a lost commit response. A preexisting identical-digest orphan recovers
//!    idempotently while any different digest fails closed with
//!    [`PublicationError::Conflict`].

use hodei_authz::VerifiedContext;
use hodei_catalog::{
    AssetDisposition, CatalogError, CatalogReader, CatalogWriter, PackageCoordinates, Precondition,
    Publication, RepositoryDescriptor,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation};

use crate::app_state::AppState;
use crate::authorization::AuthorizeResourceUseCase;
use crate::quota::{ContentTransition, QuotaAdmission, QuotaGate, QuotaRefusal};
use crate::resolution::{PolicyDecision, ResolutionError, authorize_repository};

/// Default retry ceiling for optimistic snapshot transitions under contention.
pub const DEFAULT_MAX_ATTEMPTS: usize = 6;

/// Compile-time proof that a verified caller passed Cedar authorization
/// (`upload_asset`) and targeted a repository mode that accepts client writes.
///
/// The fields are private to this module so no external caller can forge an
/// `AuthorizedWrite` without passing [`authorize_write`] or
/// [`authorize_write_with`]:
///
/// ```compile_fail
/// use hodei_artifacts_api::publication::AuthorizedWrite;
///
/// fn forge(existing: AuthorizedWrite) -> AuthorizedWrite {
///     AuthorizedWrite { ..existing }
/// }
/// ```
///
/// Write use cases require `&AuthorizedWrite`, so attempting to invoke
/// [`update_snapshot`] without passing the write gate fails to compile:
///
/// ```compile_fail
/// use hodei_artifacts_api::publication::{
///     PublicationPorts, SnapshotSpec, SnapshotTransition, update_snapshot,
/// };
///
/// async fn bypass(ports: &PublicationPorts<'_>, spec: &SnapshotSpec) {
///     let _ = update_snapshot::<_, ()>(ports, spec, |_| Ok(SnapshotTransition::Unchanged)).await;
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AuthorizedWrite {
    context: VerifiedContext,
    repository: RepositoryDescriptor,
    decision: PolicyDecision,
}

impl AuthorizedWrite {
    /// Returns the verified caller context authorized for this write.
    pub fn context(&self) -> &VerifiedContext {
        &self.context
    }

    /// Returns the repository descriptor authorized for this write.
    pub fn repository(&self) -> &RepositoryDescriptor {
        &self.repository
    }

    /// Returns the Cedar policy decision produced by the write gate.
    pub fn decision(&self) -> &PolicyDecision {
        &self.decision
    }

    /// Returns the verified account identifier.
    pub fn account(&self) -> &str {
        self.context.account().as_str()
    }

    /// Returns the verified principal subject (actor) recorded on publications.
    pub fn actor(&self) -> &str {
        self.context.principal().subject().as_str()
    }

    /// Returns the authorized repository key.
    pub fn repo_key(&self) -> &str {
        &self.repository.repo_key
    }
}

/// Typed application error produced by the shared write gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteGateError {
    /// Missing or invalid credentials.
    Unauthorized,
    /// Cedar denied `upload_asset` on the target repository.
    Forbidden,
    /// Caller is authorized by Cedar, but the repository mode does not accept writes.
    MethodNotAllowed,
    /// Required policy, identity, or catalog dependency is unavailable.
    Unavailable,
    /// Cedar returned an indeterminate decision or failed internally.
    Internal,
}

impl From<WriteGateError> for ResolutionError {
    fn from(error: WriteGateError) -> Self {
        match error {
            WriteGateError::Unauthorized => ResolutionError::Unauthorized,
            WriteGateError::Forbidden => ResolutionError::Forbidden,
            WriteGateError::MethodNotAllowed => {
                ResolutionError::MethodNotAllowed("this repository does not accept uploads")
            }
            WriteGateError::Unavailable => ResolutionError::Unavailable,
            WriteGateError::Internal => ResolutionError::Internal,
        }
    }
}

/// Evaluates the single shared write gate using an explicit authorizer use case:
///
/// 1. Cedar authorization for [`crate::actions::upload_asset`] runs **first**.
/// 2. [`hodei_catalog::RepositoryMode::accepts_client_writes`] runs **second**.
///
/// Only when both checks pass is an [`AuthorizedWrite`] witness constructed.
pub fn authorize_write_with(
    authorize_resource: &AuthorizeResourceUseCase,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<AuthorizedWrite, WriteGateError> {
    let decision = authorize_repository(
        authorize_resource,
        context,
        crate::actions::upload_asset(),
        repository,
    )
    .map_err(|error| match error {
        ResolutionError::Unauthorized => WriteGateError::Unauthorized,
        ResolutionError::Forbidden => WriteGateError::Forbidden,
        ResolutionError::Unavailable => WriteGateError::Unavailable,
        _ => WriteGateError::Internal,
    })?;

    // Repository mode is checked only after Cedar so unauthorized callers
    // receive the same 403 Forbidden across hosted, proxy, and group repos.
    if !repository.mode.accepts_client_writes() {
        return Err(WriteGateError::MethodNotAllowed);
    }

    Ok(AuthorizedWrite {
        context: context.clone(),
        repository: repository.clone(),
        decision,
    })
}

/// Evaluates the single shared write gate against the application's Cedar
/// authorizer in [`AppState`].
pub fn authorize_write(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<AuthorizedWrite, WriteGateError> {
    authorize_write_with(&state.authorize_resource, context, repository)
}

/// Application ports required by publication operations, decoupled from HTTP.
pub struct PublicationPorts<'a> {
    pub reader: &'a dyn CatalogReader,
    pub writer: &'a dyn CatalogWriter,
    pub store: &'a dyn BlobStore,
    pub quota: &'a QuotaGate,
    pub max_body_size: usize,
}

impl<'a> PublicationPorts<'a> {
    /// Borrows the catalog, CAS blob store, and quota ledger from [`AppState`].
    pub fn from_state(state: &'a AppState) -> Result<Self, PublicationError> {
        let reader = state
            .catalog_reader
            .as_deref()
            .ok_or(PublicationError::Unavailable)?;
        let writer = state
            .catalog_writer
            .as_deref()
            .ok_or(PublicationError::Unavailable)?;
        let store = state
            .content_store
            .as_deref()
            .ok_or(PublicationError::Unavailable)?;
        Ok(Self {
            reader,
            writer,
            store,
            quota: &state.quota,
            max_body_size: state.max_body_size,
        })
    }
}

/// Typed application error for CAS, quota, and catalog publication operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicationError {
    /// Target asset or repository does not exist in this scope.
    NotFound,
    /// Catalog denied the operation.
    Forbidden,
    /// Target path already holds conflicting content.
    Conflict,
    /// Conditional publication precondition did not match.
    PreconditionFailed,
    /// Publication payload or coordinates were malformed.
    InvalidRequest,
    /// Serialized snapshot exceeds the configured service size limit.
    PayloadTooLarge,
    /// Account storage or concurrency quota refused the write.
    Quota(QuotaRefusal),
    /// Catalog or blob store is unavailable.
    Unavailable,
    /// Blob corruption, schema mismatch, or unexpected internal failure.
    Internal,
}

impl PublicationError {
    fn from_catalog(error: &CatalogError) -> Self {
        match error {
            CatalogError::Missing { .. } | CatalogError::ModeNotImplemented { .. } => {
                Self::NotFound
            }
            CatalogError::Denied { .. } => Self::Forbidden,
            CatalogError::Conflict { .. } => Self::Conflict,
            CatalogError::PreconditionFailed { .. } => Self::PreconditionFailed,
            CatalogError::InvalidRequest { .. } => Self::InvalidRequest,
            CatalogError::SchemaMismatch { .. } | CatalogError::Corrupt { .. } => Self::Internal,
            CatalogError::Unavailable { .. } => Self::Unavailable,
        }
    }

    fn from_blob(error: &BlobError) -> Self {
        match error {
            BlobError::NotFound => Self::NotFound,
            BlobError::Unavailable(_) => Self::Unavailable,
            BlobError::Corrupted { .. }
            | BlobError::LengthMismatch { .. }
            | BlobError::DigestMismatch { .. }
            | BlobError::UnsupportedAlgorithm(_)
            | BlobError::SessionClosed => Self::Internal,
        }
    }
}

impl PublicationError {
    /// The verdict of the quota, in the language of the publication
    /// errors: the refusal of the quota is a `413`/`429`, and an
    /// authority that cannot answer is a `503` -- the deployment does
    /// not know whether the bytes fit, and it says so.
    fn from_admission(admission: QuotaAdmission) -> Self {
        match admission {
            QuotaAdmission::Refused(refusal) => Self::Quota(refusal),
            QuotaAdmission::Unavailable(_) => Self::Unavailable,
        }
    }
}

impl From<PublicationError> for ResolutionError {
    fn from(error: PublicationError) -> Self {
        match error {
            PublicationError::NotFound => ResolutionError::NotFound,
            PublicationError::Forbidden => ResolutionError::Forbidden,
            PublicationError::Conflict => {
                ResolutionError::Conflict("the path already holds another content")
            }
            PublicationError::PreconditionFailed => ResolutionError::PreconditionFailed,
            PublicationError::InvalidRequest => {
                ResolutionError::BadRequest("the publication is not well formed")
            }
            PublicationError::PayloadTooLarge => ResolutionError::PayloadTooLarge,
            PublicationError::Quota(refusal) => ResolutionError::Quota(refusal),
            PublicationError::Unavailable => ResolutionError::Unavailable,
            PublicationError::Internal => ResolutionError::Internal,
        }
    }
}

/// Request to publish an immutable artifact asset into the catalog.
#[derive(Debug, Clone)]
pub struct ImmutableAssetPublication {
    pub asset_path: String,
    pub coordinates: PackageCoordinates,
    pub digest: ContentDigest,
    pub size_bytes: u64,
    pub correlation_id: String,
}

/// Whether phase 1 created a brand-new immutable catalog asset or observed an
/// existing asset already holding the exact same content digest (idempotent
/// recovery after an interrupted phase 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmutableDisposition {
    /// This attempt created the catalog asset and owns rollback responsibility
    /// if phase 2 fails.
    Created,
    /// An earlier attempt had already published this exact digest at the asset
    /// path (for example after a crash or failed compensation between phase 1
    /// and phase 2).
    AlreadyPresentSameDigest,
}

/// Typed application outcome of publishing an immutable artifact asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImmutableOutcome {
    pub digest: ContentDigest,
    pub disposition: ImmutableDisposition,
}

impl ImmutableOutcome {
    /// Returns `true` when this attempt created the asset row (rather than
    /// recovering an identical-digest row written by an earlier attempt).
    pub fn created(&self) -> bool {
        self.disposition == ImmutableDisposition::Created
    }
}

/// Publishes an immutable artifact asset (`overwrite: false`, no precondition),
/// requiring an [`AuthorizedWrite`] witness.
pub async fn publish_immutable(
    ports: &PublicationPorts<'_>,
    authorized: &AuthorizedWrite,
    request: ImmutableAssetPublication,
) -> Result<ImmutableOutcome, PublicationError> {
    let expected_digest = request.digest.clone();
    let publication = Publication {
        repository: authorized.repo_key().to_string(),
        asset_path: request.asset_path,
        coordinates: request.coordinates,
        digest: request.digest,
        size_bytes: request.size_bytes,
        tags: Vec::new(),
        actor: authorized.actor().to_string(),
        correlation_id: request.correlation_id,
        overwrite: false,
        precondition: None,
        subject: None,
    };
    let outcome = ports
        .writer
        .publish(authorized.account(), publication)
        .await
        .map_err(|error| PublicationError::from_catalog(&error))?;
    if outcome.reference.digest != expected_digest {
        return Err(PublicationError::Conflict);
    }
    let disposition = if outcome.created && outcome.disposition == AssetDisposition::Created {
        ImmutableDisposition::Created
    } else {
        ImmutableDisposition::AlreadyPresentSameDigest
    };
    Ok(ImmutableOutcome {
        digest: outcome.reference.digest,
        disposition,
    })
}

/// Convenience wrapper around [`publish_immutable`] using [`AppState`].
pub async fn publish_immutable_in_state(
    state: &AppState,
    authorized: &AuthorizedWrite,
    request: ImmutableAssetPublication,
) -> Result<ImmutableOutcome, PublicationError> {
    let ports = PublicationPorts::from_state(state)?;
    publish_immutable(&ports, authorized, request).await
}

/// Publishes an immutable artifact asset with strict digest-verified idempotent
/// recovery.
///
/// If the target path does not yet exist, the asset is created and reported as
/// [`ImmutableDisposition::Created`]. If an earlier attempt already published
/// the exact same digest and byte length at the same path (for example because
/// the process crashed or compensation failed between phase 1 and phase 2),
/// this function verifies the stored asset digest and size and returns
/// [`ImmutableDisposition::AlreadyPresentSameDigest`] so the caller can
/// complete phase 2.
///
/// Any existing asset or version coordinates carrying a **different** digest or
/// byte length fails closed with [`PublicationError::Conflict`].
pub async fn publish_immutable_idempotent(
    ports: &PublicationPorts<'_>,
    authorized: &AuthorizedWrite,
    request: ImmutableAssetPublication,
) -> Result<ImmutableOutcome, PublicationError> {
    let asset_path = request.asset_path.clone();
    let expected_digest = request.digest.clone();
    let expected_size_bytes = request.size_bytes;

    match publish_immutable(ports, authorized, request).await {
        Ok(outcome) => Ok(outcome),
        Err(PublicationError::Conflict) => {
            match ports
                .reader
                .asset(authorized.account(), authorized.repo_key(), &asset_path)
                .await
            {
                Ok(existing)
                    if existing.digest == expected_digest
                        && existing.size_bytes == expected_size_bytes =>
                {
                    Ok(ImmutableOutcome {
                        digest: existing.digest,
                        disposition: ImmutableDisposition::AlreadyPresentSameDigest,
                    })
                }
                Ok(_) | Err(CatalogError::Missing { .. }) => Err(PublicationError::Conflict),
                Err(error) => Err(PublicationError::from_catalog(&error)),
            }
        }
        Err(error) => Err(error),
    }
}

/// Verifies that the catalog artifact already matches `artifact` (digest and
/// byte length) when the snapshot transform reported [`SnapshotTransition::Unchanged`].
///
/// If the artifact already exists with a different digest or size, fails closed
/// with [`PublicationError::Conflict`]. If the artifact row is missing despite
/// the snapshot announcing it, heals it idempotently via
/// [`publish_immutable_idempotent`].
async fn ensure_artifact_present_for_unchanged_snapshot(
    ports: &PublicationPorts<'_>,
    authorized: &AuthorizedWrite,
    artifact: ImmutableAssetPublication,
) -> Result<ImmutableOutcome, PublicationError> {
    match ports
        .reader
        .asset(
            authorized.account(),
            authorized.repo_key(),
            &artifact.asset_path,
        )
        .await
    {
        Ok(existing)
            if existing.digest == artifact.digest && existing.size_bytes == artifact.size_bytes =>
        {
            Ok(ImmutableOutcome {
                digest: existing.digest,
                disposition: ImmutableDisposition::AlreadyPresentSameDigest,
            })
        }
        Ok(_) => Err(PublicationError::Conflict),
        Err(CatalogError::Missing { .. }) => {
            publish_immutable_idempotent(ports, authorized, artifact).await
        }
        Err(error) => Err(PublicationError::from_catalog(&error)),
    }
}

/// Parameters describing an optimistic snapshot asset update.
#[derive(Debug, Clone)]
pub struct SnapshotSpec {
    pub asset_path: String,
    pub coordinates_name: String,
    pub create: bool,
    pub correlation_id: String,
    pub max_attempts: usize,
}

impl SnapshotSpec {
    /// Creates a snapshot specification using [`DEFAULT_MAX_ATTEMPTS`].
    pub fn new(
        asset_path: impl Into<String>,
        coordinates_name: impl Into<String>,
        create: bool,
        correlation_id: impl Into<String>,
    ) -> Self {
        Self {
            asset_path: asset_path.into(),
            coordinates_name: coordinates_name.into(),
            create,
            correlation_id: correlation_id.into(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }

    /// Overrides the maximum optimistic retry attempts (clamped to at least 1).
    #[must_use]
    pub fn with_max_attempts(mut self, max_attempts: usize) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }
}

/// Decision returned by a protocol adapter's pure document transform callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotTransition {
    /// No logical modification was required; skip CAS write and catalog commit.
    Unchanged,
    /// Persist these serialized snapshot bytes and move the asset pointer.
    Publish(Vec<u8>),
}

/// Typed application outcome of an optimistic snapshot update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// A new snapshot was stored in CAS and committed under its precondition.
    Published {
        digest: ContentDigest,
        attempts: usize,
    },
    /// The protocol transform reported no change against the current snapshot.
    Unchanged { digest: Option<ContentDigest> },
}

impl SnapshotOutcome {
    /// Whether this transition published a new snapshot.
    pub fn changed(&self) -> bool {
        matches!(self, Self::Published { .. })
    }

    /// The resulting snapshot digest, if a snapshot exists.
    pub fn digest(&self) -> Option<&ContentDigest> {
        match self {
            Self::Published { digest, .. } => Some(digest),
            Self::Unchanged { digest } => digest.as_ref(),
        }
    }
}

/// Typed application error for optimistic snapshot transitions.
#[derive(Debug)]
pub enum SnapshotError<E> {
    /// Target snapshot does not exist and `create` is false.
    NotFound,
    /// Retry ceiling exhausted due to concurrent writers.
    Contended { attempts: usize },
    /// Underlying CAS, quota, or catalog failure.
    Publication(PublicationError),
    /// Protocol-specific validation or transform error returned by the adapter.
    Transform(E),
}

/// Reads the current snapshot, applies the protocol adapter's `transform`, and
/// publishes the resulting bytes under an optimistic catalog precondition
/// (`Precondition::Present` / `Precondition::Absent`), retrying on
/// `PreconditionFailed` or race `Conflict` up to `spec.max_attempts`.
///
/// Requires an [`AuthorizedWrite`] witness so callers cannot bypass Cedar +
/// repository-mode authorization.
pub async fn update_snapshot<F, E>(
    ports: &PublicationPorts<'_>,
    authorized: &AuthorizedWrite,
    spec: &SnapshotSpec,
    mut transform: F,
) -> Result<SnapshotOutcome, SnapshotError<E>>
where
    F: FnMut(Option<&[u8]>) -> Result<SnapshotTransition, E>,
{
    let max_attempts = spec.max_attempts.max(1);
    for attempt in 1..=max_attempts {
        let current = match ports
            .reader
            .asset(
                authorized.account(),
                authorized.repo_key(),
                &spec.asset_path,
            )
            .await
        {
            Ok(asset) => Some(asset),
            Err(CatalogError::Missing { .. }) => None,
            Err(error) => {
                return Err(SnapshotError::Publication(PublicationError::from_catalog(
                    &error,
                )));
            }
        };

        let (current_bytes, precondition) = match &current {
            Some(asset) => {
                let bytes = ports.store.get(&asset.digest).await.map_err(|error| {
                    SnapshotError::Publication(PublicationError::from_blob(&error))
                })?;
                (
                    Some(bytes),
                    Precondition::Present(vec![asset.digest.clone()]),
                )
            }
            None if spec.create => (None, Precondition::Absent),
            None => return Err(SnapshotError::NotFound),
        };

        let next_bytes =
            match transform(current_bytes.as_deref()).map_err(SnapshotError::Transform)? {
                SnapshotTransition::Unchanged => {
                    return Ok(SnapshotOutcome::Unchanged {
                        digest: current.map(|asset| asset.digest),
                    });
                }
                SnapshotTransition::Publish(bytes) => bytes,
            };

        let (digest, length) = store_snapshot_bytes(ports, authorized.account(), &next_bytes)
            .await
            .map_err(SnapshotError::Publication)?;

        let publication = Publication {
            repository: authorized.repo_key().to_string(),
            asset_path: spec.asset_path.clone(),
            // Each snapshot is content-addressed by its digest, so previous
            // snapshots remain intact and a catalog conflict on commit only
            // reflects a concurrent pointer race.
            coordinates: PackageCoordinates {
                package_name: spec.coordinates_name.clone(),
                package_version: digest.value.clone(),
            },
            digest: digest.clone(),
            size_bytes: length,
            tags: Vec::new(),
            actor: authorized.actor().to_string(),
            correlation_id: spec.correlation_id.clone(),
            overwrite: true,
            precondition: Some(precondition),
            subject: None,
        };

        match ports
            .writer
            .publish(authorized.account(), publication)
            .await
        {
            Ok(outcome) => {
                return Ok(SnapshotOutcome::Published {
                    digest: outcome.reference.digest,
                    attempts: attempt,
                });
            }
            Err(CatalogError::PreconditionFailed { .. } | CatalogError::Conflict { .. }) => {
                continue;
            }
            Err(error) => {
                return Err(SnapshotError::Publication(PublicationError::from_catalog(
                    &error,
                )));
            }
        }
    }

    Err(SnapshotError::Contended {
        attempts: max_attempts,
    })
}

/// Convenience wrapper around [`update_snapshot`] using [`AppState`].
pub async fn update_snapshot_in_state<F, E>(
    state: &AppState,
    authorized: &AuthorizedWrite,
    spec: &SnapshotSpec,
    transform: F,
) -> Result<SnapshotOutcome, SnapshotError<E>>
where
    F: FnMut(Option<&[u8]>) -> Result<SnapshotTransition, E>,
{
    let ports = PublicationPorts::from_state(state).map_err(SnapshotError::Publication)?;
    update_snapshot(&ports, authorized, spec, transform).await
}

/// Typed application outcome of an atomic artifact-and-snapshot publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoPhasePublishOutcome {
    pub artifact: ImmutableOutcome,
    pub snapshot: SnapshotOutcome,
}

/// Typed application error of an atomic artifact-and-snapshot publication.
#[derive(Debug)]
pub enum TwoPhasePublishError<E> {
    /// The immutable artifact invariant failed.
    ///
    /// `PublicationError::Conflict` means the path or version coordinates
    /// already hold a different digest or size and must fail closed without
    /// modifying the snapshot.
    Artifact(PublicationError),
    /// The snapshot read, protocol transform, CAS persistence, or atomic
    /// commit failed.
    ///
    /// Because artifact and snapshot commit in a single atomic catalog
    /// transaction, no rollback deletion is ever executed: a failure before
    /// commit leaves neither asset modified, and a lost response after commit
    /// leaves both assets durably consistent.
    Snapshot(SnapshotError<E>),
}

/// Executes an atomic artifact-and-snapshot publication:
///
/// 1. Reads the current snapshot (if any) and evaluates the protocol adapter's
///    pure `transform` before modifying any catalog state.
/// 2. If `transform` returns [`SnapshotTransition::Unchanged`], verifies that
///    the immutable artifact matches the exact expected digest and byte length
///    (failing closed on mismatch).
/// 3. Otherwise persists the serialized snapshot bytes into CAS and commits
///    BOTH the immutable artifact and the updated snapshot in one atomic
///    catalog transaction via `CatalogWriter::publish_pair`, retrying on
///    snapshot `PreconditionFailed` up to `snapshot_spec.max_attempts`.
///
/// Because both assets commit under one atomic transaction gate:
/// - A failing writer never leaves an uncommitted orphan artifact exposed.
/// - A writer that loses a concurrency race or loses the response after server
///   commit never issues a destructive `delete_asset` rollback that could wipe
///   out an announced artifact.
/// - A preexisting orphan carrying the exact same digest and byte length
///   recovers idempotently, while any different digest fails closed with
///   [`TwoPhasePublishError::Artifact(PublicationError::Conflict)`].
///
/// Requires `&AuthorizedWrite` so publication cannot bypass the Cedar +
/// repository-mode write gate:
///
/// ```compile_fail
/// use hodei_artifacts_api::publication::{
///     ImmutableAssetPublication, PublicationPorts, SnapshotSpec, SnapshotTransition,
///     publish_artifact_and_snapshot,
/// };
///
/// async fn bypass(
///     ports: &PublicationPorts<'_>,
///     artifact: ImmutableAssetPublication,
///     spec: &SnapshotSpec,
/// ) {
///     let _ = publish_artifact_and_snapshot::<_, ()>(
///         ports,
///         artifact,
///         spec,
///         |_| Ok(SnapshotTransition::Unchanged),
///     )
///     .await;
/// }
/// ```
pub async fn publish_artifact_and_snapshot<F, E>(
    ports: &PublicationPorts<'_>,
    authorized: &AuthorizedWrite,
    artifact: ImmutableAssetPublication,
    snapshot_spec: &SnapshotSpec,
    mut transform: F,
) -> Result<TwoPhasePublishOutcome, TwoPhasePublishError<E>>
where
    F: FnMut(Option<&[u8]>) -> Result<SnapshotTransition, E>,
{
    let max_attempts = snapshot_spec.max_attempts.max(1);
    let expected_snapshot_key = format!("{}/{}", authorized.repo_key(), snapshot_spec.asset_path);

    for attempt in 1..=max_attempts {
        let current = match ports
            .reader
            .asset(
                authorized.account(),
                authorized.repo_key(),
                &snapshot_spec.asset_path,
            )
            .await
        {
            Ok(asset) => Some(asset),
            Err(CatalogError::Missing { .. }) => None,
            Err(error) => {
                return Err(TwoPhasePublishError::Snapshot(SnapshotError::Publication(
                    PublicationError::from_catalog(&error),
                )));
            }
        };

        let (current_bytes, precondition) = match &current {
            Some(asset) => {
                let bytes = ports.store.get(&asset.digest).await.map_err(|error| {
                    TwoPhasePublishError::Snapshot(SnapshotError::Publication(
                        PublicationError::from_blob(&error),
                    ))
                })?;
                (
                    Some(bytes),
                    Precondition::Present(vec![asset.digest.clone()]),
                )
            }
            None if snapshot_spec.create => (None, Precondition::Absent),
            None => return Err(TwoPhasePublishError::Snapshot(SnapshotError::NotFound)),
        };

        let next_bytes = match transform(current_bytes.as_deref()) {
            Ok(SnapshotTransition::Unchanged) => {
                let artifact_outcome =
                    ensure_artifact_present_for_unchanged_snapshot(ports, authorized, artifact)
                        .await
                        .map_err(TwoPhasePublishError::Artifact)?;
                return Ok(TwoPhasePublishOutcome {
                    artifact: artifact_outcome,
                    snapshot: SnapshotOutcome::Unchanged {
                        digest: current.map(|asset| asset.digest),
                    },
                });
            }
            Ok(SnapshotTransition::Publish(bytes)) => bytes,
            Err(error) => {
                return Err(TwoPhasePublishError::Snapshot(SnapshotError::Transform(
                    error,
                )));
            }
        };

        let (snapshot_digest, snapshot_length) =
            store_snapshot_bytes(ports, authorized.account(), &next_bytes)
                .await
                .map_err(|error| {
                    TwoPhasePublishError::Snapshot(SnapshotError::Publication(error))
                })?;

        let artifact_publication = Publication {
            repository: authorized.repo_key().to_string(),
            asset_path: artifact.asset_path.clone(),
            coordinates: artifact.coordinates.clone(),
            digest: artifact.digest.clone(),
            size_bytes: artifact.size_bytes,
            tags: Vec::new(),
            actor: authorized.actor().to_string(),
            correlation_id: artifact.correlation_id.clone(),
            overwrite: false,
            precondition: None,
            subject: None,
        };
        let snapshot_publication = Publication {
            repository: authorized.repo_key().to_string(),
            asset_path: snapshot_spec.asset_path.clone(),
            coordinates: PackageCoordinates {
                package_name: snapshot_spec.coordinates_name.clone(),
                package_version: snapshot_digest.value.clone(),
            },
            digest: snapshot_digest.clone(),
            size_bytes: snapshot_length,
            tags: Vec::new(),
            actor: authorized.actor().to_string(),
            correlation_id: snapshot_spec.correlation_id.clone(),
            overwrite: true,
            precondition: Some(precondition),
            subject: None,
        };

        match ports
            .writer
            .publish_pair(
                authorized.account(),
                artifact_publication,
                snapshot_publication,
            )
            .await
        {
            Ok(pair) => {
                if pair.artifact.reference.digest != artifact.digest
                    || pair.artifact.asset.size_bytes != artifact.size_bytes
                {
                    return Err(TwoPhasePublishError::Artifact(PublicationError::Conflict));
                }
                let disposition = if pair.artifact.created
                    && pair.artifact.disposition == AssetDisposition::Created
                {
                    ImmutableDisposition::Created
                } else {
                    ImmutableDisposition::AlreadyPresentSameDigest
                };
                return Ok(TwoPhasePublishOutcome {
                    artifact: ImmutableOutcome {
                        digest: pair.artifact.reference.digest,
                        disposition,
                    },
                    snapshot: SnapshotOutcome::Published {
                        digest: pair.snapshot.reference.digest,
                        attempts: attempt,
                    },
                });
            }
            Err(CatalogError::PreconditionFailed { .. }) => {
                continue;
            }
            Err(CatalogError::Conflict { ref key, .. })
                if key == &snapshot_spec.asset_path || key == &expected_snapshot_key =>
            {
                continue;
            }
            Err(CatalogError::Conflict { .. }) => {
                return Err(TwoPhasePublishError::Artifact(PublicationError::Conflict));
            }
            Err(error) => {
                return Err(TwoPhasePublishError::Snapshot(SnapshotError::Publication(
                    PublicationError::from_catalog(&error),
                )));
            }
        }
    }

    Err(TwoPhasePublishError::Snapshot(SnapshotError::Contended {
        attempts: max_attempts,
    }))
}

/// Convenience wrapper around [`publish_artifact_and_snapshot`] using [`AppState`].
pub async fn publish_artifact_and_snapshot_in_state<F, E>(
    state: &AppState,
    authorized: &AuthorizedWrite,
    artifact: ImmutableAssetPublication,
    snapshot_spec: &SnapshotSpec,
    transform: F,
) -> Result<TwoPhasePublishOutcome, TwoPhasePublishError<E>>
where
    F: FnMut(Option<&[u8]>) -> Result<SnapshotTransition, E>,
{
    let ports = PublicationPorts::from_state(state).map_err(TwoPhasePublishError::Artifact)?;
    publish_artifact_and_snapshot(&ports, authorized, artifact, snapshot_spec, transform).await
}

/// Persists serialized snapshot bytes into the CAS blob store while enforcing
/// `max_body_size` and per-account quota, completely decoupled from HTTP bodies.
///
/// The unified settlement protocol (HSP-507), shared with every other
/// writer: the intent (ticket, digest, length) is declared before the
/// CAS commit; bytes this attempt introduced settle by digest, bytes
/// the CAS already held are adopted -- created as a receipt at zero
/// charge, the transition for a charge the previous protocol landed
/// without one. An existence guess no longer decides the charge: it
/// double-charged two concurrent writers and lost the charge of a
/// crash between commit and settlement forever. A successful store
/// also reconciles completed intents left by crashed writers, so CAS
/// and ledger agree without any new upload; a failed first attempt
/// leaves at most orphaned CAS bytes -- never a servable reference,
/// which only the catalog publication creates -- and shared content
/// is never deleted as a compensation.
pub(crate) async fn store_snapshot_bytes(
    ports: &PublicationPorts<'_>,
    account: &str,
    bytes: &[u8],
) -> Result<(ContentDigest, u64), PublicationError> {
    let length = bytes.len() as u64;
    if length > ports.max_body_size as u64 {
        return Err(PublicationError::PayloadTooLarge);
    }
    let mut ticket = ports
        .quota
        .begin(account, None)
        .await
        .map_err(PublicationError::from_admission)?;
    if let Err(admission) = ticket.admit(length).await {
        return Err(PublicationError::from_admission(admission));
    }

    let digest = ContentDigest::of_bytes(bytes);
    let mut session = ports
        .store
        .begin()
        .await
        .map_err(|error| PublicationError::from_blob(&error))?;
    if let Err(error) = session.append(bytes).await {
        let _ = session.abort().await;
        return Err(PublicationError::from_blob(&error));
    }
    let already_had = match ports.store.exists(&digest).await {
        Ok(exists) => exists,
        Err(error) => {
            let _ = session.abort().await;
            return Err(PublicationError::from_blob(&error));
        }
    };
    // The durable intent stands before the CAS commit (HSP-507): a
    // crash after the commit now leaves an intent the reconciler can
    // complete, instead of bytes nobody can attribute.
    if let Err(admission) = ticket
        .declare_content(
            &digest.value,
            length,
            if already_had {
                ContentTransition::Adopt
            } else {
                ContentTransition::Settle
            },
        )
        .await
    {
        let _ = session.abort().await;
        return Err(PublicationError::from_admission(admission));
    }
    let committed = match session
        .commit(CommitExpectation {
            digest: digest.clone(),
            length,
        })
        .await
    {
        Ok(committed) => committed,
        Err(error) => {
            let _ = session.abort().await;
            return Err(PublicationError::from_blob(&error));
        }
    };
    // One settlement for every writer (HSP-507): bytes this attempt
    // introduced settle by digest; bytes the CAS already held are
    // adopted, which creates the digest receipt at zero for a legacy
    // charge and lands only a crashed intent's still-owed charge.
    if already_had {
        ticket
            .adopt_content(&digest.value, length)
            .await
            .map_err(PublicationError::from_admission)?;
    } else {
        ticket
            .settle_content(&digest.value, length)
            .await
            .map_err(PublicationError::from_admission)?;
    }
    reconcile_pending_content_best_effort(ports).await;
    Ok((committed, length))
}

/// Reconciles expired publication intents against the CAS (HSP-507):
/// for each intent the durable authority still owes an answer, the
/// CAS decides -- the declared blob is there, so the commit landed
/// and the intent completes its charge without any new upload; it is
/// not there, so the commit never landed and the reservation simply
/// goes back. Returns how many intents were answered. This driver is
/// the CAS-aware half the quota reconciler cannot be: the authority
/// knows the intents, the store knows the bytes, and only the two
/// together can say whether a crashed attempt published. Over the
/// two collaborators it needs, for writers that hold a store and a
/// quota gate without publication ports (the shared stream writer
/// in `resolution`).
pub(crate) async fn reconcile_pending_content_with(
    store: &dyn BlobStore,
    quota: &QuotaGate,
) -> Result<usize, PublicationError> {
    let mut reconciled = 0;
    let intents = quota
        .pending_content_intents()
        .await
        .map_err(PublicationError::from_admission)?;
    for intent in &intents {
        let digest = ContentDigest::sha256(intent.content_id.clone());
        match store.exists(&digest).await {
            Ok(true) => {
                if quota
                    .complete_content_intent(intent)
                    .await
                    .map_err(PublicationError::from_admission)?
                {
                    reconciled += 1;
                }
            }
            Ok(false) => {
                quota
                    .release_content_intent(intent)
                    .await
                    .map_err(PublicationError::from_admission)?;
                reconciled += 1;
            }
            Err(error) => return Err(PublicationError::from_blob(&error)),
        }
    }
    Ok(reconciled)
}

/// [`reconcile_pending_content_with`] without letting an unrelated intent
/// fail a publication that already succeeded: the next successful
/// store drives it again, and the lease keeps every intent answerable
/// until someone does.
pub(crate) async fn reconcile_pending_content_best_effort(ports: &PublicationPorts<'_>) {
    reconcile_pending_content_best_effort_with(ports.store, ports.quota).await;
}

/// [`reconcile_pending_content_with`] in its best-effort form, for
/// writers that hold a store and a quota gate directly.
pub(crate) async fn reconcile_pending_content_best_effort_with(
    store: &dyn BlobStore,
    quota: &QuotaGate,
) {
    if let Err(error) = reconcile_pending_content_with(store, quota).await {
        tracing::warn!(
            ?error,
            "expired publication intents could not be reconciled against the CAS"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use hodei_authz::{
        AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
        DenyReason, IndeterminateReason, PrincipalAuthenticator, PrincipalClaims, PrincipalId,
        VerifiedContext, verify_principal,
    };
    use hodei_catalog::{
        AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogReader,
        CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Precondition,
        Publication, PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor,
        RepositoryFormat, RepositoryMode, TrustState,
    };
    use hodei_evidence::domain::content::ContentDigest;
    use hodei_hub::blob::{BlobStore, FileBlobStore};
    use kernel::Hrn as CanonicalHrn;

    use super::{
        ImmutableAssetPublication, PublicationError, PublicationPorts, SnapshotError,
        SnapshotOutcome, SnapshotSpec, SnapshotTransition, WriteGateError, authorize_write_with,
        publish_immutable, update_snapshot,
    };
    use crate::authorization::{AuthorizeResourceUseCase, AuthorizerPort};
    use crate::quota::{QuotaGate, QuotaLimits};

    struct PermitAuthorizer;
    impl AuthorizerPort for PermitAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Permit
        }
    }

    struct DenyAuthorizer;
    impl AuthorizerPort for DenyAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Deny(DenyReason::NoMatchingPolicy)
        }
    }

    struct IndeterminateAuthorizer;
    impl AuthorizerPort for IndeterminateAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Indeterminate(IndeterminateReason::EvaluationError)
        }
    }

    struct StaticAuth;
    #[async_trait]
    impl PrincipalAuthenticator for StaticAuth {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Ok(PrincipalClaims::new(
                PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                AccountId::new("acme").unwrap(),
            ))
        }
    }

    async fn test_context() -> VerifiedContext {
        VerifiedContext::from_principal(
            verify_principal(&StaticAuth, &Credentials::bearer("token"))
                .await
                .unwrap(),
        )
    }

    fn repository_with(
        repo_key: &str,
        format: RepositoryFormat,
        mode: RepositoryMode,
    ) -> RepositoryDescriptor {
        let now = chrono::Utc::now();
        RepositoryDescriptor {
            repo_key: repo_key.to_string(),
            account: "acme".to_string(),
            hrn: CanonicalHrn::from_string(&format!(
                "hrn:hodei:artifacts:eu:acme:repository/{repo_key}"
            ))
            .unwrap(),
            format,
            mode,
            config: RepositoryConfig {
                version: 3,
                digest_scope: DigestScope::Global,
                config_settings: serde_json::json!({}),
            },
            created_at: now,
            updated_at: now,
        }
    }

    /// Minimal in-memory catalog that can inject a deterministic number of
    /// `PreconditionFailed` races before letting a publish commit.
    struct FlakySnapshotCatalog {
        current: Mutex<Option<AssetRecord>>,
        precondition_failures_remaining: AtomicUsize,
        publish_calls: AtomicUsize,
        observed_preconditions: Mutex<Vec<Option<Precondition>>>,
    }

    impl FlakySnapshotCatalog {
        fn new(precondition_failures: usize) -> Self {
            Self {
                current: Mutex::new(None),
                precondition_failures_remaining: AtomicUsize::new(precondition_failures),
                publish_calls: AtomicUsize::new(0),
                observed_preconditions: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl CatalogReader for FlakySnapshotCatalog {
        async fn repository(
            &self,
            _principal_account: &str,
            repo_key: &str,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            Err(CatalogError::Missing {
                kind: "repository",
                key: repo_key.to_string(),
            })
        }

        async fn assets_under(
            &self,
            _principal_account: &str,
            _repository: &str,
            _prefix: &str,
        ) -> Result<Vec<AssetRecord>, CatalogError> {
            Ok(vec![])
        }

        async fn asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
        ) -> Result<AssetRecord, CatalogError> {
            self.current
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "asset",
                    key: asset_path.to_string(),
                })
        }

        async fn version(
            &self,
            _principal_account: &str,
            _repository: &str,
            coordinates: &PackageCoordinates,
        ) -> Result<PackageVersion, CatalogError> {
            Err(CatalogError::Missing {
                kind: "version",
                key: coordinates.package_name.clone(),
            })
        }

        async fn tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn reference(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
        ) -> Result<BlobReference, CatalogError> {
            Err(CatalogError::Missing {
                kind: "reference",
                key: asset_path.to_string(),
            })
        }

        async fn tags(
            &self,
            _principal_account: &str,
            _repository: &str,
        ) -> Result<Vec<MutableTag>, CatalogError> {
            Ok(vec![])
        }

        async fn referrers(
            &self,
            _principal_account: &str,
            _repository: &str,
            _subject: &ContentDigest,
        ) -> Result<Vec<ReferrerRecord>, CatalogError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl CatalogWriter for FlakySnapshotCatalog {
        async fn create_repository(
            &self,
            _principal_account: &str,
            descriptor: RepositoryDescriptor,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            Ok(descriptor)
        }

        async fn update_config(
            &self,
            _principal_account: &str,
            repo_key: &str,
            _config: RepositoryConfig,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            Err(CatalogError::Missing {
                kind: "repository",
                key: repo_key.to_string(),
            })
        }

        async fn publish(
            &self,
            principal_account: &str,
            publication: Publication,
        ) -> Result<PublishOutcome, CatalogError> {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);
            self.observed_preconditions
                .lock()
                .unwrap()
                .push(publication.precondition.clone());

            let remaining = self.precondition_failures_remaining.load(Ordering::SeqCst);
            if remaining > 0 {
                self.precondition_failures_remaining
                    .fetch_sub(1, Ordering::SeqCst);
                return Err(CatalogError::PreconditionFailed {
                    kind: "asset",
                    key: publication.asset_path,
                    detail: "concurrent writer moved pointer".to_string(),
                });
            }

            if !publication.overwrite && self.current.lock().unwrap().is_some() {
                return Err(CatalogError::Conflict {
                    kind: "asset",
                    key: publication.asset_path,
                    detail: "immutable asset exists".to_string(),
                });
            }

            let now = chrono::Utc::now();
            let version = PackageVersion {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                published_at: now,
            };
            let asset = AssetRecord {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                coordinates: publication.coordinates,
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                subject: publication.subject,
                updated_at: now,
            };
            let reference = BlobReference {
                account: principal_account.to_string(),
                repository: publication.repository,
                asset_path: publication.asset_path,
                digest: publication.digest,
                scope: DigestScope::Global,
                size_bytes: publication.size_bytes,
                trust_state: TrustState::Quarantined,
                updated_at: now,
            };
            let mut guard = self.current.lock().unwrap();
            let created = guard.is_none();
            *guard = Some(asset.clone());
            Ok(PublishOutcome {
                version,
                asset,
                reference,
                created,
                disposition: if created {
                    AssetDisposition::Created
                } else {
                    AssetDisposition::Replaced
                },
            })
        }

        async fn move_tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn move_asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<AssetRecord, CatalogError> {
            Err(CatalogError::Missing {
                kind: "asset",
                key: asset_path.to_string(),
            })
        }

        async fn delete_asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            _asset_path: &str,
            _actor: &str,
            _correlation_id: &str,
        ) -> Result<AssetDeletion, CatalogError> {
            Ok(AssetDeletion {
                removed: false,
                released: vec![],
                versions_removed: 0,
                settled: true,
                partial: false,
            })
        }
    }

    #[tokio::test]
    async fn write_gate_runs_cedar_before_mode_across_formats_and_modes() {
        let context = test_context().await;
        let deny = AuthorizeResourceUseCase::new(Arc::new(DenyAuthorizer));
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let indeterminate = AuthorizeResourceUseCase::new(Arc::new(IndeterminateAuthorizer));

        for format in [RepositoryFormat::Npm, RepositoryFormat::PyPi] {
            for mode in [
                RepositoryMode::Hosted,
                RepositoryMode::Proxy,
                RepositoryMode::Group,
            ] {
                let repo = repository_with("repo", format, mode);
                // Denied caller ALWAYS gets Forbidden (403), even on Proxy and Group.
                assert_eq!(
                    authorize_write_with(&deny, &context, &repo).unwrap_err(),
                    WriteGateError::Forbidden,
                    "format={format:?} mode={mode:?} must fail with Forbidden before mode check"
                );
                // Indeterminate Cedar decision never leaks as MethodNotAllowed.
                assert_eq!(
                    authorize_write_with(&indeterminate, &context, &repo).unwrap_err(),
                    WriteGateError::Internal
                );
            }

            // Authorized caller: Hosted succeeds with witness; Proxy/Group return MethodNotAllowed (405).
            let hosted = repository_with("hosted", format, RepositoryMode::Hosted);
            let witness = authorize_write_with(&permit, &context, &hosted)
                .expect("hosted repo with permit must produce AuthorizedWrite witness");
            assert_eq!(witness.account(), "acme");
            assert_eq!(witness.repo_key(), "hosted");
            assert_eq!(witness.decision().action, crate::actions::upload_asset());
            assert_eq!(witness.decision().repository_revision, 3);

            for readonly_mode in [RepositoryMode::Proxy, RepositoryMode::Group] {
                let repo = repository_with("readonly", format, readonly_mode);
                assert_eq!(
                    authorize_write_with(&permit, &context, &repo).unwrap_err(),
                    WriteGateError::MethodNotAllowed,
                    "authorized write on format={format:?} mode={readonly_mode:?} must return MethodNotAllowed"
                );
            }
        }
    }

    #[tokio::test]
    async fn update_snapshot_retries_on_precondition_failed_and_returns_typed_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FlakySnapshotCatalog::new(2);
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with("npm-hosted", RepositoryFormat::Npm, RepositoryMode::Hosted);
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let spec = SnapshotSpec::new("pkg", "pkg#packument", true, "corr-1");
        let mut transform_runs = 0usize;
        let outcome = update_snapshot::<_, &'static str>(&ports, &write, &spec, |current| {
            transform_runs += 1;
            assert!(current.is_none());
            Ok(SnapshotTransition::Publish(
                format!(r#"{{"attempt":{transform_runs}}}"#).into_bytes(),
            ))
        })
        .await
        .expect("third attempt should commit");

        let expected_digest = ContentDigest::of_bytes(br#"{"attempt":3}"#);
        assert_eq!(
            outcome,
            SnapshotOutcome::Published {
                digest: expected_digest.clone(),
                attempts: 3,
            }
        );
        assert!(outcome.changed());
        assert_eq!(outcome.digest(), Some(&expected_digest));
        assert_eq!(catalog.publish_calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            *catalog.observed_preconditions.lock().unwrap(),
            vec![
                Some(Precondition::Absent),
                Some(Precondition::Absent),
                Some(Precondition::Absent),
            ]
        );

        // Subsequent update with Unchanged skips CAS and catalog write entirely.
        let unchanged = update_snapshot::<_, &'static str>(&ports, &write, &spec, |current| {
            assert_eq!(current, Some(br#"{"attempt":3}"#.as_slice()));
            Ok(SnapshotTransition::Unchanged)
        })
        .await
        .expect("unchanged should succeed");
        assert_eq!(
            unchanged,
            SnapshotOutcome::Unchanged {
                digest: Some(expected_digest.clone()),
            }
        );
        assert!(!unchanged.changed());
        assert_eq!(catalog.publish_calls.load(Ordering::SeqCst), 3);

        // Next update sees Precondition::Present(expected_digest).
        let updated = update_snapshot::<_, &'static str>(&ports, &write, &spec, |current| {
            assert_eq!(current, Some(br#"{"attempt":3}"#.as_slice()));
            Ok(SnapshotTransition::Publish(br#"{"v":2}"#.to_vec()))
        })
        .await
        .expect("update should succeed");
        assert!(matches!(
            updated,
            SnapshotOutcome::Published { attempts: 1, .. }
        ));
        assert_eq!(
            catalog.observed_preconditions.lock().unwrap().last(),
            Some(&Some(Precondition::Present(vec![expected_digest])))
        );
    }

    #[tokio::test]
    async fn update_snapshot_reports_contended_when_attempts_are_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FlakySnapshotCatalog::new(10);
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with(
            "pypi-hosted",
            RepositoryFormat::PyPi,
            RepositoryMode::Hosted,
        );
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let spec = SnapshotSpec::new("demo", "demo#project", true, "corr-2").with_max_attempts(4);
        let error = update_snapshot::<_, &'static str>(&ports, &write, &spec, |_| {
            Ok(SnapshotTransition::Publish(b"{}".to_vec()))
        })
        .await
        .expect_err("exhausted retries must return Contended");

        assert!(matches!(error, SnapshotError::Contended { attempts: 4 }));
        assert_eq!(catalog.publish_calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn update_snapshot_returns_not_found_when_missing_and_create_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FlakySnapshotCatalog::new(0);
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with("npm-hosted", RepositoryFormat::Npm, RepositoryMode::Hosted);
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let spec = SnapshotSpec::new("missing", "missing#packument", false, "corr-3");
        let error = update_snapshot::<_, &'static str>(&ports, &write, &spec, |_| {
            Ok(SnapshotTransition::Publish(b"{}".to_vec()))
        })
        .await
        .expect_err("missing snapshot with create=false must fail with NotFound");

        assert!(matches!(error, SnapshotError::NotFound));
        assert_eq!(catalog.publish_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn publish_immutable_requires_witness_and_surfaces_typed_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FlakySnapshotCatalog::new(0);
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with("npm-hosted", RepositoryFormat::Npm, RepositoryMode::Hosted);
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let digest = ContentDigest::of_bytes(b"tarball-bytes");
        let req = ImmutableAssetPublication {
            asset_path: "pkg/-/pkg-1.0.0.tgz".to_string(),
            coordinates: PackageCoordinates {
                package_name: "pkg".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: digest.clone(),
            size_bytes: 13,
            correlation_id: "corr-4".to_string(),
        };

        let first = publish_immutable(&ports, &write, req.clone())
            .await
            .expect("first immutable publish succeeds");
        assert_eq!(first.digest, digest);

        let second = publish_immutable(&ports, &write, req)
            .await
            .expect_err("second immutable publish conflicts");
        assert_eq!(second, PublicationError::Conflict);
    }

    #[tokio::test]
    async fn atomic_pair_publish_leaves_no_orphan_when_snapshot_commit_fails() {
        use super::{
            ImmutableDisposition, TwoPhasePublishError, publish_artifact_and_snapshot,
            test_support::FaultInjectingCatalog,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FaultInjectingCatalog::default();
        catalog.add_repository(
            "acme",
            "npm-hosted",
            RepositoryFormat::Npm,
            serde_json::json!({}),
        );
        // Inject an outage on the atomic pair commit targeting the packument path.
        catalog.fail_publish_on("pkg", 1, || {
            CatalogError::unavailable("injected pair commit outage")
        });
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with("npm-hosted", RepositoryFormat::Npm, RepositoryMode::Hosted);
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let digest = ContentDigest::of_bytes(b"tarball-v1");
        let artifact = ImmutableAssetPublication {
            asset_path: "pkg/-/pkg-1.0.0.tgz".to_string(),
            coordinates: PackageCoordinates {
                package_name: "pkg".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: digest.clone(),
            size_bytes: 10,
            correlation_id: "corr-comp-1".to_string(),
        };
        let spec = SnapshotSpec::new("pkg", "pkg#packument", true, "corr-comp-1");

        let err = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact.clone(),
            &spec,
            |_| Ok(SnapshotTransition::Publish(br#"{"v":"1.0.0"}"#.to_vec())),
        )
        .await
        .expect_err("pair commit outage must fail closed");

        assert!(
            matches!(
                err,
                TwoPhasePublishError::Snapshot(SnapshotError::Publication(
                    PublicationError::Unavailable
                ))
            ),
            "expected Unavailable snapshot error, got {err:?}"
        );
        assert_eq!(
            catalog.delete_calls(),
            0,
            "atomic pair commit must never perform destructive rollback deletes"
        );
        assert_eq!(
            catalog.asset_count(),
            0,
            "failed atomic commit must leave neither artifact nor snapshot"
        );

        // Retry after the outage clears succeeds cleanly from scratch.
        let ok = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact,
            &spec,
            |_| Ok(SnapshotTransition::Publish(br#"{"v":"1.0.0"}"#.to_vec())),
        )
        .await
        .expect("retry after outage must succeed");
        assert_eq!(ok.artifact.disposition, ImmutableDisposition::Created);
        assert_eq!(ok.artifact.digest, digest);
        assert!(ok.snapshot.changed());
        assert_eq!(catalog.asset_count(), 2);
    }

    #[tokio::test]
    async fn atomic_pair_publish_recovers_preexisting_orphan_and_rejects_different_digest() {
        use super::{
            ImmutableDisposition, TwoPhasePublishError, publish_artifact_and_snapshot,
            test_support::FaultInjectingCatalog,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FaultInjectingCatalog::default();
        catalog.add_repository(
            "acme",
            "pypi-hosted",
            RepositoryFormat::PyPi,
            serde_json::json!({}),
        );
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with(
            "pypi-hosted",
            RepositoryFormat::PyPi,
            RepositoryMode::Hosted,
        );
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let digest_a = ContentDigest::of_bytes(b"wheel-bytes-a");
        let digest_b = ContentDigest::of_bytes(b"wheel-bytes-different");
        let artifact_a = ImmutableAssetPublication {
            asset_path: "demo/demo-1.0.0-py3-none-any.whl".to_string(),
            coordinates: PackageCoordinates {
                package_name: "demo/demo-1.0.0-py3-none-any.whl".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: digest_a.clone(),
            size_bytes: 13,
            correlation_id: "corr-rec-1".to_string(),
        };
        let spec = SnapshotSpec::new("demo", "demo#project", true, "corr-rec-1");

        // 1. Seed a preexisting orphan artifact (without a project index).
        publish_immutable(&ports, &write, artifact_a.clone())
            .await
            .expect("seed preexisting orphan");
        assert_eq!(catalog.asset_count(), 1);
        assert!(catalog.has_asset("acme", "pypi-hosted", "demo/demo-1.0.0-py3-none-any.whl"));
        assert!(!catalog.has_asset("acme", "pypi-hosted", "demo"));

        // 2. Retry with a DIFFERENT digest must fail closed with Conflict without creating snapshot.
        let artifact_b = ImmutableAssetPublication {
            digest: digest_b,
            size_bytes: 21,
            ..artifact_a.clone()
        };
        let conflict = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact_b,
            &spec,
            |_| Ok(SnapshotTransition::Publish(br#"{"name":"demo"}"#.to_vec())),
        )
        .await
        .expect_err("different digest must fail closed");
        assert!(matches!(
            conflict,
            TwoPhasePublishError::Artifact(PublicationError::Conflict)
        ));
        assert!(!catalog.has_asset("acme", "pypi-hosted", "demo"));
        assert_eq!(
            catalog
                .asset("acme", "pypi-hosted", "demo/demo-1.0.0-py3-none-any.whl")
                .await
                .unwrap()
                .digest,
            digest_a
        );

        // 3. Retry with the EXACT SAME digest recovers idempotently and commits the snapshot.
        let recovered = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact_a,
            &spec,
            |_| Ok(SnapshotTransition::Publish(br#"{"name":"demo"}"#.to_vec())),
        )
        .await
        .expect("identical-digest retry must recover idempotently");
        assert_eq!(
            recovered.artifact.disposition,
            ImmutableDisposition::AlreadyPresentSameDigest
        );
        assert_eq!(recovered.artifact.digest, digest_a);
        assert!(recovered.snapshot.changed());
        assert!(catalog.has_asset("acme", "pypi-hosted", "demo"));
        assert_eq!(catalog.delete_calls(), 0);
    }

    #[tokio::test]
    async fn concurrent_writer_interleaving_never_deletes_or_corrupts_announced_artifact() {
        use super::{
            ImmutableDisposition, TwoPhasePublishError, publish_artifact_and_snapshot,
            test_support::FaultInjectingCatalog,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository(
            "acme",
            "npm-hosted",
            RepositoryFormat::Npm,
            serde_json::json!({}),
        );
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: catalog.as_ref(),
            writer: catalog.as_ref(),
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with("npm-hosted", RepositoryFormat::Npm, RepositoryMode::Hosted);
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let digest = ContentDigest::of_bytes(b"tarball-concurrent-race");
        let artifact = ImmutableAssetPublication {
            asset_path: "race/-/race-1.0.0.tgz".to_string(),
            coordinates: PackageCoordinates {
                package_name: "race".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: digest.clone(),
            size_bytes: 23,
            correlation_id: "corr-writer-a".to_string(),
        };
        let spec = SnapshotSpec::new("race", "race#packument", true, "corr-writer-a");

        // Interleave Writer B committing BOTH the artifact and snapshot right
        // before Writer A enters `publish_pair`, AND also inject a transient
        // outage on Writer A's attempt to prove Writer A never deletes Writer B's
        // committed artifact under either contention or failure.
        let winning_snapshot_bytes = br#"{"versions":{"1.0.0":{"owner":"writer-b"}}}"#.to_vec();
        let winning_snapshot_digest = {
            let mut session = store.begin().await.unwrap();
            session.append(&winning_snapshot_bytes).await.unwrap();
            let d = ContentDigest::of_bytes(&winning_snapshot_bytes);
            session
                .commit(hodei_hub::blob::CommitExpectation {
                    digest: d.clone(),
                    length: winning_snapshot_bytes.len() as u64,
                })
                .await
                .unwrap()
        };

        let catalog_for_b = Arc::clone(&catalog);
        let digest_for_b = digest.clone();
        let snap_digest_for_b = winning_snapshot_digest.clone();
        let snap_len_for_b = winning_snapshot_bytes.len() as u64;
        catalog.on_next_publish_pair(move || {
            catalog_for_b.seed_committed_pair(
                "acme",
                "npm-hosted",
                "race/-/race-1.0.0.tgz",
                PackageCoordinates {
                    package_name: "race".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest_for_b,
                23,
                "race",
                PackageCoordinates {
                    package_name: "race#packument".to_string(),
                    package_version: snap_digest_for_b.value.clone(),
                },
                snap_digest_for_b,
                snap_len_for_b,
            );
        });

        // Writer A starts when snapshot is absent, Writer B wins before commit,
        // Writer A receives PreconditionFailed, re-reads Writer B's snapshot,
        // and its transform rejects duplicate version ("version_exists").
        let err = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact.clone(),
            &spec,
            |current| match current {
                None => Ok(SnapshotTransition::Publish(
                    br#"{"versions":{"1.0.0":{"owner":"writer-a"}}}"#.to_vec(),
                )),
                Some(bytes) if bytes == winning_snapshot_bytes.as_slice() => Err("version_exists"),
                Some(_) => Err("unexpected_snapshot"),
            },
        )
        .await
        .expect_err("loser writer must observe version_exists after Writer B commits");

        assert!(matches!(
            err,
            TwoPhasePublishError::Snapshot(SnapshotError::Transform("version_exists"))
        ));
        assert_eq!(catalog.delete_calls(), 0);
        // Writer B's artifact AND snapshot remain intact and consistent.
        let stored_art = catalog
            .asset("acme", "npm-hosted", "race/-/race-1.0.0.tgz")
            .await
            .expect("winning artifact must survive");
        assert_eq!(stored_art.digest, digest);
        let stored_snap = catalog
            .asset("acme", "npm-hosted", "race")
            .await
            .expect("winning snapshot must survive");
        assert_eq!(stored_snap.digest, winning_snapshot_digest);

        // Now verify an idempotent transform (PyPI-style) resolves Unchanged
        // without mutating or deleting anything.
        let idempotent = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact,
            &spec,
            |current| {
                assert_eq!(current, Some(winning_snapshot_bytes.as_slice()));
                Ok(SnapshotTransition::Unchanged)
            },
        )
        .await
        .expect("idempotent transform must succeed cleanly");
        assert_eq!(
            idempotent.artifact.disposition,
            ImmutableDisposition::AlreadyPresentSameDigest
        );
        assert_eq!(idempotent.artifact.digest, digest);
        assert!(!idempotent.snapshot.changed());
        assert_eq!(catalog.delete_calls(), 0);
    }

    #[tokio::test]
    async fn lost_response_after_commit_preserves_pair_and_recovers_idempotently() {
        use super::{
            ImmutableDisposition, TwoPhasePublishError, publish_artifact_and_snapshot,
            test_support::FaultInjectingCatalog,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        let catalog = FaultInjectingCatalog::default();
        catalog.add_repository(
            "acme",
            "pypi-hosted",
            RepositoryFormat::PyPi,
            serde_json::json!({}),
        );
        // Commit succeeds on server, then response is lost on the wire.
        catalog.lose_response_after_commit_on("lostpkg", 1);

        let quota = QuotaGate::shaping(QuotaLimits::default());
        let ports = PublicationPorts {
            reader: &catalog,
            writer: &catalog,
            store: &store,
            quota: &quota,
            max_body_size: 64 * 1024,
        };

        let context = test_context().await;
        let permit = AuthorizeResourceUseCase::new(Arc::new(PermitAuthorizer));
        let repo = repository_with(
            "pypi-hosted",
            RepositoryFormat::PyPi,
            RepositoryMode::Hosted,
        );
        let write = authorize_write_with(&permit, &context, &repo).unwrap();

        let digest_a = ContentDigest::of_bytes(b"wheel-lost-response-a");
        let digest_b = ContentDigest::of_bytes(b"wheel-lost-response-DIFFERENT");
        let artifact_a = ImmutableAssetPublication {
            asset_path: "lostpkg/lostpkg-1.0.0-py3-none-any.whl".to_string(),
            coordinates: PackageCoordinates {
                package_name: "lostpkg/lostpkg-1.0.0-py3-none-any.whl".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: digest_a.clone(),
            size_bytes: 21,
            correlation_id: "corr-lost-1".to_string(),
        };
        let spec = SnapshotSpec::new("lostpkg", "lostpkg#project", true, "corr-lost-1");
        let index_bytes = br#"{"file":"lostpkg-1.0.0-py3-none-any.whl"}"#.to_vec();

        // 1. Server commits BOTH artifact and snapshot, then transport drops the reply.
        let err = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact_a.clone(),
            &spec,
            |_| Ok(SnapshotTransition::Publish(index_bytes.clone())),
        )
        .await
        .expect_err("lost response surfaces as Unavailable");
        assert!(matches!(
            err,
            TwoPhasePublishError::Snapshot(SnapshotError::Publication(
                PublicationError::Unavailable
            ))
        ));
        assert_eq!(
            catalog.delete_calls(),
            0,
            "lost response must never trigger destructive rollback deletion"
        );
        // Both committed rows survive intact.
        assert_eq!(catalog.asset_count(), 2);
        assert_eq!(
            catalog
                .asset(
                    "acme",
                    "pypi-hosted",
                    "lostpkg/lostpkg-1.0.0-py3-none-any.whl"
                )
                .await
                .unwrap()
                .digest,
            digest_a
        );
        assert!(catalog.has_asset("acme", "pypi-hosted", "lostpkg"));

        // 2. Retrying with a DIFFERENT digest while snapshot reports Unchanged still fails closed.
        let artifact_b = ImmutableAssetPublication {
            digest: digest_b,
            size_bytes: 29,
            ..artifact_a.clone()
        };
        let conflict = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact_b,
            &spec,
            |current| {
                assert_eq!(current, Some(index_bytes.as_slice()));
                Ok(SnapshotTransition::Unchanged)
            },
        )
        .await
        .expect_err("different digest must fail closed even on unchanged snapshot");
        assert!(matches!(
            conflict,
            TwoPhasePublishError::Artifact(PublicationError::Conflict)
        ));

        // 3. Retrying with the EXACT SAME digest succeeds idempotently without rewriting or deleting.
        let quota_before_retry = quota.usage("acme").stored_bytes;
        let ok = publish_artifact_and_snapshot::<_, &'static str>(
            &ports,
            &write,
            artifact_a,
            &spec,
            |current| {
                assert_eq!(current, Some(index_bytes.as_slice()));
                Ok(SnapshotTransition::Unchanged)
            },
        )
        .await
        .expect("identical-digest retry after lost response must succeed idempotently");
        assert_eq!(
            ok.artifact.disposition,
            ImmutableDisposition::AlreadyPresentSameDigest
        );
        assert_eq!(ok.artifact.digest, digest_a);
        assert!(!ok.snapshot.changed());
        assert_eq!(quota.usage("acme").stored_bytes, quota_before_retry);
        assert_eq!(catalog.delete_calls(), 0);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use chrono::Utc;
    use hodei_catalog::{
        AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogReader,
        CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Precondition,
        Publication, PublishOutcome, PublishPairOutcome, ReferrerRecord, RepositoryConfig,
        RepositoryDescriptor, RepositoryFormat, RepositoryMode, TrustState,
    };
    use hodei_evidence::domain::content::ContentDigest;
    use kernel::Hrn;

    struct PublishFault {
        remaining: usize,
        make_error: Box<dyn Fn() -> CatalogError + Send + Sync>,
    }

    type PairHook = Box<dyn FnOnce() + Send + Sync>;

    #[derive(Default)]
    struct CatalogState {
        repos: HashMap<(String, String), RepositoryDescriptor>,
        assets: HashMap<(String, String, String), AssetRecord>,
        publish_faults: HashMap<String, PublishFault>,
        lost_response_after_commit: HashMap<String, usize>,
        delete_faults_remaining: usize,
        before_publish_pair: Option<PairHook>,
    }

    /// In-memory `CatalogReader + CatalogWriter` with atomic `publish_pair`
    /// semantics and deterministic per-path fault / interleaving injection.
    #[derive(Default)]
    pub(crate) struct FaultInjectingCatalog {
        state: Mutex<CatalogState>,
        publish_calls: AtomicUsize,
        delete_calls: AtomicUsize,
    }

    impl FaultInjectingCatalog {
        pub(crate) fn add_repository(
            &self,
            account: &str,
            repo_key: &str,
            format: RepositoryFormat,
            settings: serde_json::Value,
        ) {
            let now = Utc::now();
            let hrn = Hrn::from_string(&format!(
                "hrn:hodei:artifacts:eu:{account}:repository/{repo_key}"
            ))
            .expect("valid hrn");
            let descriptor = RepositoryDescriptor {
                repo_key: repo_key.to_string(),
                account: account.to_string(),
                hrn,
                format,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig {
                    version: 1,
                    digest_scope: DigestScope::Global,
                    config_settings: settings,
                },
                created_at: now,
                updated_at: now,
            };
            self.state
                .lock()
                .unwrap()
                .repos
                .insert((account.to_string(), repo_key.to_string()), descriptor);
        }

        pub(crate) fn fail_publish_on<F>(&self, asset_path: &str, times: usize, make_error: F)
        where
            F: Fn() -> CatalogError + Send + Sync + 'static,
        {
            self.state.lock().unwrap().publish_faults.insert(
                asset_path.to_string(),
                PublishFault {
                    remaining: times,
                    make_error: Box::new(make_error),
                },
            );
        }

        /// Commits the pair atomically on the server and then returns a
        /// simulated transport `Unavailable` error to the caller.
        pub(crate) fn lose_response_after_commit_on(&self, snapshot_path: &str, times: usize) {
            self.state
                .lock()
                .unwrap()
                .lost_response_after_commit
                .insert(snapshot_path.to_string(), times);
        }

        /// Registers a one-shot hook executed immediately before the next
        /// `publish_pair` critical section (without holding the catalog lock)
        /// so tests can deterministically interleave a concurrent writer.
        pub(crate) fn on_next_publish_pair<F>(&self, hook: F)
        where
            F: FnOnce() + Send + Sync + 'static,
        {
            self.state.lock().unwrap().before_publish_pair = Some(Box::new(hook));
        }

        /// Atomically inserts both an artifact and its snapshot directly into
        /// the in-memory catalog (simulating a concurrent winning writer).
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn seed_committed_pair(
            &self,
            account: &str,
            repo: &str,
            artifact_path: &str,
            artifact_coords: PackageCoordinates,
            artifact_digest: ContentDigest,
            artifact_size: u64,
            snapshot_path: &str,
            snapshot_coords: PackageCoordinates,
            snapshot_digest: ContentDigest,
            snapshot_size: u64,
        ) {
            let now = Utc::now();
            let mut guard = self.state.lock().unwrap();
            guard.assets.insert(
                (
                    account.to_string(),
                    repo.to_string(),
                    artifact_path.to_string(),
                ),
                AssetRecord {
                    account: account.to_string(),
                    repository: repo.to_string(),
                    asset_path: artifact_path.to_string(),
                    coordinates: artifact_coords,
                    digest: artifact_digest,
                    size_bytes: artifact_size,
                    subject: None,
                    updated_at: now,
                },
            );
            guard.assets.insert(
                (
                    account.to_string(),
                    repo.to_string(),
                    snapshot_path.to_string(),
                ),
                AssetRecord {
                    account: account.to_string(),
                    repository: repo.to_string(),
                    asset_path: snapshot_path.to_string(),
                    coordinates: snapshot_coords,
                    digest: snapshot_digest,
                    size_bytes: snapshot_size,
                    subject: None,
                    updated_at: now,
                },
            );
        }

        #[allow(dead_code)]
        pub(crate) fn fail_next_deletes(&self, times: usize) {
            self.state.lock().unwrap().delete_faults_remaining = times;
        }

        pub(crate) fn asset_count(&self) -> usize {
            self.state.lock().unwrap().assets.len()
        }

        pub(crate) fn has_asset(&self, account: &str, repo: &str, asset_path: &str) -> bool {
            self.state.lock().unwrap().assets.contains_key(&(
                account.to_string(),
                repo.to_string(),
                asset_path.to_string(),
            ))
        }

        pub(crate) fn delete_calls(&self) -> usize {
            self.delete_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CatalogReader for FaultInjectingCatalog {
        async fn repository(
            &self,
            principal_account: &str,
            repo_key: &str,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .repos
                .get(&(principal_account.to_string(), repo_key.to_string()))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })
        }

        async fn assets_under(
            &self,
            principal_account: &str,
            repository: &str,
            prefix: &str,
        ) -> Result<Vec<AssetRecord>, CatalogError> {
            let mut found: Vec<AssetRecord> = self
                .state
                .lock()
                .unwrap()
                .assets
                .values()
                .filter(|asset| {
                    asset.account == principal_account
                        && asset.repository == repository
                        && asset.asset_path.starts_with(prefix)
                })
                .cloned()
                .collect();
            found.sort_by(|a, b| a.asset_path.cmp(&b.asset_path));
            Ok(found)
        }

        async fn asset(
            &self,
            principal_account: &str,
            repository: &str,
            asset_path: &str,
        ) -> Result<AssetRecord, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .assets
                .get(&(
                    principal_account.to_string(),
                    repository.to_string(),
                    asset_path.to_string(),
                ))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "asset",
                    key: asset_path.to_string(),
                })
        }

        async fn version(
            &self,
            _principal_account: &str,
            _repository: &str,
            coordinates: &PackageCoordinates,
        ) -> Result<PackageVersion, CatalogError> {
            Err(CatalogError::Missing {
                kind: "version",
                key: coordinates.package_name.clone(),
            })
        }

        async fn tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn reference(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
        ) -> Result<BlobReference, CatalogError> {
            Err(CatalogError::Missing {
                kind: "reference",
                key: asset_path.to_string(),
            })
        }

        async fn tags(
            &self,
            _principal_account: &str,
            _repository: &str,
        ) -> Result<Vec<MutableTag>, CatalogError> {
            Ok(vec![])
        }

        async fn referrers(
            &self,
            _principal_account: &str,
            _repository: &str,
            _subject: &ContentDigest,
        ) -> Result<Vec<ReferrerRecord>, CatalogError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl CatalogWriter for FaultInjectingCatalog {
        async fn create_repository(
            &self,
            principal_account: &str,
            descriptor: RepositoryDescriptor,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state.lock().unwrap().repos.insert(
                (principal_account.to_string(), descriptor.repo_key.clone()),
                descriptor.clone(),
            );
            Ok(descriptor)
        }

        async fn update_config(
            &self,
            principal_account: &str,
            repo_key: &str,
            config: RepositoryConfig,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            let mut guard = self.state.lock().unwrap();
            let repo = guard
                .repos
                .get_mut(&(principal_account.to_string(), repo_key.to_string()))
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })?;
            repo.config = config;
            Ok(repo.clone())
        }

        async fn publish(
            &self,
            principal_account: &str,
            publication: Publication,
        ) -> Result<PublishOutcome, CatalogError> {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);
            let mut guard = self.state.lock().unwrap();
            if let Some(fault) = guard.publish_faults.get_mut(&publication.asset_path)
                && fault.remaining > 0
            {
                fault.remaining -= 1;
                return Err((fault.make_error)());
            }

            let key = (
                principal_account.to_string(),
                publication.repository.clone(),
                publication.asset_path.clone(),
            );
            let existing = guard.assets.get(&key);
            if let Some(precondition) = &publication.precondition {
                match precondition {
                    Precondition::Absent if existing.is_some() => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: publication.asset_path.clone(),
                            detail: "asset already exists".into(),
                        });
                    }
                    Precondition::Present(expected) => match existing {
                        Some(current) if expected.contains(&current.digest) => {}
                        _ => {
                            return Err(CatalogError::PreconditionFailed {
                                kind: "asset",
                                key: publication.asset_path.clone(),
                                detail: "digest mismatch".into(),
                            });
                        }
                    },
                    _ => {}
                }
            }
            if !publication.overwrite && existing.is_some() {
                return Err(CatalogError::Conflict {
                    kind: "asset",
                    key: publication.asset_path.clone(),
                    detail: "asset already exists".into(),
                });
            }

            let now = Utc::now();
            let version = PackageVersion {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                published_at: now,
            };
            let asset = AssetRecord {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                subject: publication.subject.clone(),
                updated_at: now,
            };
            let reference = BlobReference {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                digest: publication.digest.clone(),
                scope: DigestScope::Global,
                size_bytes: publication.size_bytes,
                trust_state: TrustState::Quarantined,
                updated_at: now,
            };
            let created = existing.is_none();
            guard.assets.insert(key, asset.clone());
            Ok(PublishOutcome {
                version,
                asset,
                reference,
                created,
                disposition: if created {
                    AssetDisposition::Created
                } else {
                    AssetDisposition::Replaced
                },
            })
        }

        async fn publish_pair(
            &self,
            principal_account: &str,
            artifact: Publication,
            snapshot: Publication,
        ) -> Result<PublishPairOutcome, CatalogError> {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);

            // Execute optional interleaving hook outside the lock so tests can
            // commit a competing writer deterministically before this attempt.
            let hook = self.state.lock().unwrap().before_publish_pair.take();
            if let Some(hook) = hook {
                hook();
            }

            let mut guard = self.state.lock().unwrap();

            // Check injected pre-commit faults on either artifact or snapshot path.
            for path in [&artifact.asset_path, &snapshot.asset_path] {
                if let Some(fault) = guard.publish_faults.get_mut(path)
                    && fault.remaining > 0
                {
                    fault.remaining -= 1;
                    return Err((fault.make_error)());
                }
            }

            let art_key = (
                principal_account.to_string(),
                artifact.repository.clone(),
                artifact.asset_path.clone(),
            );
            let snap_key = (
                principal_account.to_string(),
                snapshot.repository.clone(),
                snapshot.asset_path.clone(),
            );

            // 1. Validate artifact immutability atomically (same digest+size is
            //    preserved idempotently; different digest or size fails closed).
            let existing_art = guard.assets.get(&art_key).cloned();
            let art_created = match &existing_art {
                None => true,
                Some(existing)
                    if existing.digest == artifact.digest
                        && existing.size_bytes == artifact.size_bytes =>
                {
                    false
                }
                Some(_) => {
                    return Err(CatalogError::Conflict {
                        kind: "asset",
                        key: format!("{}/{}", artifact.repository, artifact.asset_path),
                        detail: "immutable artifact path already holds other content".into(),
                    });
                }
            };

            // 2. Validate snapshot precondition atomically before writing either key.
            let existing_snap = guard.assets.get(&snap_key).cloned();
            if let Some(precondition) = &snapshot.precondition {
                match precondition {
                    Precondition::Absent if existing_snap.is_some() => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: format!("{}/{}", snapshot.repository, snapshot.asset_path),
                            detail: "snapshot already exists".into(),
                        });
                    }
                    Precondition::Present(expected) => match &existing_snap {
                        Some(current) if expected.contains(&current.digest) => {}
                        _ => {
                            return Err(CatalogError::PreconditionFailed {
                                kind: "asset",
                                key: format!("{}/{}", snapshot.repository, snapshot.asset_path),
                                detail: "snapshot digest mismatch".into(),
                            });
                        }
                    },
                    _ => {}
                }
            }

            // 3. Commit BOTH artifact and snapshot atomically under the same lock.
            let now = Utc::now();
            let art_record = match existing_art {
                Some(existing) => existing,
                None => {
                    let record = AssetRecord {
                        account: principal_account.to_string(),
                        repository: artifact.repository.clone(),
                        asset_path: artifact.asset_path.clone(),
                        coordinates: artifact.coordinates.clone(),
                        digest: artifact.digest.clone(),
                        size_bytes: artifact.size_bytes,
                        subject: artifact.subject.clone(),
                        updated_at: now,
                    };
                    guard.assets.insert(art_key, record.clone());
                    record
                }
            };
            let snap_created = existing_snap.is_none();
            let snap_record = AssetRecord {
                account: principal_account.to_string(),
                repository: snapshot.repository.clone(),
                asset_path: snapshot.asset_path.clone(),
                coordinates: snapshot.coordinates.clone(),
                digest: snapshot.digest.clone(),
                size_bytes: snapshot.size_bytes,
                subject: snapshot.subject.clone(),
                updated_at: now,
            };
            guard.assets.insert(snap_key, snap_record.clone());

            // Simulate a response lost on the wire AFTER durable server commit.
            if let Some(remaining) = guard
                .lost_response_after_commit
                .get_mut(&snapshot.asset_path)
                && *remaining > 0
            {
                *remaining -= 1;
                return Err(CatalogError::unavailable(
                    "simulated lost response after atomic pair commit",
                ));
            }

            let make_outcome =
                |pub_req: &Publication,
                 record: AssetRecord,
                 created: bool,
                 disposition: AssetDisposition| PublishOutcome {
                    version: PackageVersion {
                        account: principal_account.to_string(),
                        repository: pub_req.repository.clone(),
                        coordinates: pub_req.coordinates.clone(),
                        digest: pub_req.digest.clone(),
                        size_bytes: pub_req.size_bytes,
                        published_at: now,
                    },
                    asset: record,
                    reference: BlobReference {
                        account: principal_account.to_string(),
                        repository: pub_req.repository.clone(),
                        asset_path: pub_req.asset_path.clone(),
                        digest: pub_req.digest.clone(),
                        scope: DigestScope::Global,
                        size_bytes: pub_req.size_bytes,
                        trust_state: TrustState::Quarantined,
                        updated_at: now,
                    },
                    created,
                    disposition,
                };

            Ok(PublishPairOutcome {
                artifact: make_outcome(
                    &artifact,
                    art_record,
                    art_created,
                    if art_created {
                        AssetDisposition::Created
                    } else {
                        AssetDisposition::Unchanged
                    },
                ),
                snapshot: make_outcome(
                    &snapshot,
                    snap_record,
                    true,
                    if snap_created {
                        AssetDisposition::Created
                    } else {
                        AssetDisposition::Replaced
                    },
                ),
            })
        }

        async fn move_tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn move_asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<AssetRecord, CatalogError> {
            Err(CatalogError::Missing {
                kind: "asset",
                key: asset_path.to_string(),
            })
        }

        async fn delete_asset(
            &self,
            principal_account: &str,
            repository: &str,
            asset_path: &str,
            _actor: &str,
            _correlation_id: &str,
        ) -> Result<AssetDeletion, CatalogError> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            let mut guard = self.state.lock().unwrap();
            if guard.delete_faults_remaining > 0 {
                guard.delete_faults_remaining -= 1;
                return Err(CatalogError::unavailable("injected rollback delete outage"));
            }
            let key = (
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            );
            if let Some(removed) = guard.assets.remove(&key) {
                Ok(AssetDeletion {
                    removed: true,
                    released: vec![removed.digest],
                    versions_removed: 1,
                    settled: true,
                    partial: false,
                })
            } else {
                Ok(AssetDeletion {
                    removed: false,
                    released: vec![],
                    versions_removed: 0,
                    settled: true,
                    partial: false,
                })
            }
        }
    }
}
