//! Application State for Hodei Artifacts API
//!
//! This module defines the AppState that holds all use cases and dependencies
//! injected throughout the application. All use cases are stored as trait objects
//! (ports) to enable dependency inversion and testability.
//!
//! # Architecture
//!
//! AppState follows the Composition Root pattern:
//! - It only holds ports (traits), no concrete implementations
//! - It is built by the composition_root
//! - It is cloned and injected into every Axum handler

use crate::audit::{AuditSink, TracingAuditSink};
use crate::authorization::{AuthorizeResourceUseCase, AuthorizerPort};
use crate::composition_root::CompositionRoot;
use crate::evidence::{EmptyEvidenceReader, EvidenceReader};
use hodei_authz::{AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims};
use hodei_catalog::{
    AptSnapshotStore, CatalogReader, CatalogSearch, CatalogWriter, RpmSnapshotStore,
};
use hodei_hub::blob::BlobStore;
use hodei_hub::integrity_manifest::ManifestAuthority;
use hodei_iam::register_iam_schema::ports::RegisterIamSchemaPort;
use hodei_policies::build_schema::ports::BuildSchemaPort;
use hodei_policies::evaluate_policies::ports::EvaluatePoliciesPort;
use hodei_policies::load_schema::ports::LoadSchemaPort;
use hodei_policies::playground_evaluate::ports::PlaygroundEvaluatePort;
use hodei_policies::register_action_type::ports::RegisterActionTypePort;
use hodei_policies::register_entity_type::ports::RegisterEntityTypePort;
use hodei_policies::validate_policy::port::ValidatePolicyPort;
use kernel::application::ports::clock::Identity;
use std::sync::Arc;

/// The process-local route readings of one S3 content store.
///
/// A port and not a concrete dependency: the metrics handler reads the
/// four snapshots the store already publishes (write route, read route,
/// staging cleanup, publication settlements) without knowing the store's
/// client or bucket, and a deployment whose content store is not S3
/// carries no handle at all, so its metrics section says
/// `not_configured` instead of fabricated zero counters.
pub trait S3Observability: Send + Sync {
    /// The instant of the write route's counters.
    fn the_write_route_snapshot(&self) -> hodei_hub_s3::WriteRouteSnapshot;

    /// The instant of the read route's counters.
    fn the_read_route_snapshot(&self) -> hodei_hub_s3::ReadRouteSnapshot;

    /// The instant of the staging cleanups.
    fn the_staging_cleanup_snapshot(&self) -> hodei_hub_s3::StagingCleanupSnapshot;

    /// The instant of the publication settlements.
    fn the_settlements(&self) -> hodei_hub_s3::PublicationSettlements;
}

impl S3Observability for hodei_hub_s3::S3BlobStore {
    fn the_write_route_snapshot(&self) -> hodei_hub_s3::WriteRouteSnapshot {
        hodei_hub_s3::S3BlobStore::the_write_route_snapshot(self)
    }

    fn the_read_route_snapshot(&self) -> hodei_hub_s3::ReadRouteSnapshot {
        hodei_hub_s3::S3BlobStore::the_read_route_snapshot(self)
    }

    fn the_staging_cleanup_snapshot(&self) -> hodei_hub_s3::StagingCleanupSnapshot {
        hodei_hub_s3::S3BlobStore::the_staging_cleanup_snapshot(self)
    }

    fn the_settlements(&self) -> hodei_hub_s3::PublicationSettlements {
        hodei_hub_s3::S3BlobStore::the_settlement_snapshot(self)
    }
}

/// Fail-closed authenticator used until a real credential adapter is configured.
///
/// Every request without an injected authenticator is refused; it is never
/// opened by `admin_api_enabled`.
struct DenyAllAuthenticator;

#[async_trait::async_trait]
impl PrincipalAuthenticator for DenyAllAuthenticator {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        Err(AuthenticationError::InvalidCredentials)
    }
}

/// Application state containing all use case ports
///
/// This struct is cloned into every Axum handler and provides access to
/// all the business logic through ports (traits). This allows:
/// - Total decoupling between handlers and implementations
/// - Easy testing with mocks
/// - Compliance with the Dependency Inversion Principle
#[derive(Clone)]
#[allow(dead_code)]
pub struct AppState {
    /// Schema version currently active in the system
    #[allow(dead_code)]
    pub schema_version: String,

    // ============================================================
    // Ports of hodei-policies
    // ============================================================
    /// Port for registering entity types
    #[allow(dead_code)]
    pub register_entity_type: Arc<dyn RegisterEntityTypePort>,

    /// Port for registering action types
    #[allow(dead_code)]
    pub register_action_type: Arc<dyn RegisterActionTypePort>,

    /// Port for building and persisting schemas
    pub build_schema: Arc<dyn BuildSchemaPort>,

    /// Port for loading schemas from storage
    pub load_schema: Arc<dyn LoadSchemaPort>,

    /// Port for validating Cedar policies
    pub validate_policy: Arc<dyn ValidatePolicyPort>,

    /// Port for evaluating authorization policies
    #[allow(dead_code)]
    pub evaluate_policies: Arc<dyn EvaluatePoliciesPort>,

    /// Port for playground policy evaluation
    pub playground_evaluate: Arc<dyn PlaygroundEvaluatePort>,

    // ============================================================
    // Ports of hodei-iam
    // ============================================================
    /// Port for registering IAM schema
    pub register_iam_schema: Arc<dyn RegisterIamSchemaPort>,

    /// Port for creating IAM policies
    pub create_policy: Arc<dyn hodei_iam::features::create_policy::ports::CreatePolicyUseCasePort>,

    /// Port for getting IAM policies
    pub get_policy: Arc<dyn hodei_iam::features::get_policy::ports::PolicyReader>,

    /// Port for listing IAM policies
    pub list_policies: Arc<dyn hodei_iam::features::list_policies::ports::PolicyLister>,

    /// Port for updating IAM policies
    pub update_policy: Arc<dyn hodei_iam::features::update_policy::ports::UpdatePolicyPort>,

    /// Port for deleting IAM policies
    pub delete_policy: Arc<dyn hodei_iam::features::delete_policy::ports::DeletePolicyPort>,

    /// Port for evaluating the IAM policies of a principal
    pub evaluate_iam_policies:
        Arc<dyn hodei_iam::features::evaluate_iam_policies::ports::EvaluateIamPoliciesPort>,

    /// Shared authorization port and the real use case that consumes it.
    pub(crate) authorization: Arc<dyn AuthorizerPort>,
    pub authorize_resource: Arc<AuthorizeResourceUseCase>,
    pub(crate) authenticator: Arc<dyn PrincipalAuthenticator>,
    /// The source of verified credential expirations, when the wired
    /// authenticator can contribute one (the house JWT authenticator
    /// does). Optional and fail-closed: a seam that must declare a
    /// lifetime refuses instead of inventing one.
    pub(crate) credential_expiry: Option<Arc<dyn crate::auth::CredentialExpiry>>,
    /// The reader of the accepted evidence.
    ///
    /// The trust capsule is assembled from the evidence that is there, and
    /// the evidence is read through a port and not through a concrete
    /// store.
    pub(crate) evidence_reader: Arc<dyn EvidenceReader>,
    /// The admission of execution receipts (HSP-37), when the evidence
    /// context is wired.
    pub(crate) receipt_limits: crate::execution_receipt::ReceiptLimits,
    pub(crate) receipt_ingestor: Option<Arc<crate::execution_receipt::ReceiptIngestor>>,
    /// The stores of the knowledge surface: the evidence, the projected
    /// graph and the producer profiles of the admissions.
    ///
    /// Optional, and fail-closed: a deployment without the evidence
    /// context answers that the surface is not served, and not that
    /// there is nothing to know.
    pub(crate) knowledge: Option<Arc<crate::handlers::knowledge::KnowledgeStores>>,
    /// The facts of risk the promotion decision measures against.
    ///
    /// It is a port and not a store: a deployment without the impact
    /// graph answers with UNMEASURED facts, and the policy that requires
    /// the risk does not grant on them.
    pub(crate) risk_facts: Arc<dyn hodei_risk_storage::subject_risk::RiskFactsReader>,
    pub(crate) audit_sink: Arc<dyn AuditSink>,
    /// The durable audit outbox, when the deployment wired one.
    ///
    /// It is the same handle the delivery worker drains: the read of
    /// the stated history and the delivery that carries it look at one
    /// store, so what the history says and what the worker does cannot
    /// disagree about which events there are. Optional, and
    /// fail-closed: a deployment without it answers that the audit
    /// history is not available, and not that there is none -- the
    /// diagnostic sink of [`Self::audit_sink`] is a log line, never a
    /// history to read back.
    pub(crate) audit_outbox: Option<Arc<dyn hodei_audit::AuditOutbox>>,
    /// The catalog: repositories, assets, versions and references.
    ///
    /// They are optional because a deployment can serve the administrative
    /// surface without serving content: without a catalog, the raw surface
    /// answers that it is not available, and not that the content does not
    /// exist -- a 404 would be a lie.
    pub(crate) catalog_reader: Option<Arc<dyn CatalogReader>>,
    pub(crate) catalog_writer: Option<Arc<dyn CatalogWriter>>,
    /// The search of the catalog.
    ///
    /// It is optional for the same reason the catalog is: a deployment
    /// that serves content without an index answers that the search is
    /// not available, and not that there is nothing to find.
    pub(crate) catalog_search: Option<Arc<dyn CatalogSearch>>,
    /// Durable storage for immutable APT group generations.
    ///
    /// Group metadata and its current pointer are unavailable when this port
    /// is not wired; handlers must fail closed rather than recomputing a view.
    pub(crate) apt_snapshot_store: Option<Arc<dyn AptSnapshotStore>>,
    /// Durable storage for verified RPM proxy generations.
    pub(crate) rpm_snapshot_store: Option<Arc<dyn RpmSnapshotStore>>,
    /// The store of content by digest.
    ///
    /// Optional for the same reason the catalog is: without it there are no
    /// bytes to serve.
    pub(crate) content_store: Option<Arc<dyn BlobStore>>,
    /// Whether the router mounts the shared repository and npm content surfaces.
    /// Set only by router construction, before its handler state is cloned.
    pub(crate) content_routes_enabled: bool,
    /// Where the verified reads (HSP-405) keep their private spool: local
    /// disk, under the deployment's own content root, wired with the
    /// store itself. `None` -- the unwired default -- means the
    /// deployment did not declare a private spool place, and the seam
    /// **refuses verified serving** with a named verdict instead of
    /// falling back to anything unverified or to a world-readable temp
    /// directory.
    pub(crate) verified_spool_dir: Option<std::path::PathBuf>,
    /// The authority of the per-fragment evidence.
    ///
    /// It is the deployment's own registry of the integrity manifests it
    /// sealed: a registration that is NOT the byte store, so a manifest
    /// whose table was rewritten together with a block does not match
    /// what was registered. It is optional because a deployment without
    /// one keeps the strict route for every read.
    pub(crate) manifest_authority: Option<Arc<dyn ManifestAuthority>>,
    /// The opt-in of the per-fragment route.
    ///
    /// Off by default: a deployment that does not declare it serves
    /// exactly what it served before -- the strict reader and its
    /// private spool.
    pub(crate) manifest_route: crate::manifest_route::ManifestRoute,
    /// The deployment's readiness probe.
    ///
    /// It is a port and not a check: the `/health/ready` handler does not
    /// know which dependencies the active profile requires, and the active
    /// profile does not know there is a handler.
    pub(crate) readiness: Arc<dyn crate::readiness::ReadinessProbe>,
    /// The garbage collection of the store of content.
    ///
    /// Optional: it needs the durable catalog (the roots) and a store that
    /// can reclaim. Without it the surface answers 501 and nothing is
    /// deleted.
    pub(crate) gc: Option<Arc<crate::gc::GcService>>,
    /// The integrity scrub of the registry: it reads the store and the
    /// catalog and reports; it never writes.
    ///
    /// Optional for the same reason as the garbage collection.
    pub(crate) scrub: Option<Arc<crate::recovery::Scrubber>>,
    /// The self-healing of one blob from the configured repair source
    /// (HSP-164). Optional and fail-closed: without a source the surface
    /// answers 501 and nothing is written.
    pub(crate) repairer: Option<Arc<crate::recovery::Repairer>>,
    /// The verified migration of blobs to the configured destination (HSP-163).
    pub(crate) migrator: Option<Arc<crate::recovery::Migrator>>,
    /// The relocation of reads and the verified retirement of the origin copy,
    /// through the location journal (HSP-325).
    pub(crate) relocator: Option<Arc<crate::recovery::Relocator>>,
    /// The read-only tiering advisor: the validated ladder and its bounds
    /// (HSP-326). Without it `GET /api/v1/storage/tiering/advice` answers 501.
    pub(crate) tiering: Option<Arc<crate::tiering::TieringAdvisor>>,
    /// Process-local, bounded observations shared by serving and advice.
    pub(crate) usage: Arc<crate::tiering::UsageObservations>,
    /// The verifier of trust passports, with the roots the operator pinned
    /// (HSP-321). Without it `POST /api/v1/passports/verify` answers 501.
    pub(crate) passport_verifier: Option<Arc<crate::passport_verify::PassportVerifier>>,
    /// The durable ledger of accepted mirror metadata (HSP-167): the highest
    /// signed `Release` date per proxy lineage. A proxy that pins a signing
    /// key and has no ledger refuses to serve its index (fail closed).
    pub(crate) mirror_metadata: Option<Arc<dyn crate::proxy::metadata_guard::MirrorMetadataLedger>>,
    /// The ledger of trust grants: which digest the trusted channel of a
    /// repository may serve.
    ///
    /// Optional, and fail-closed: a repository with the trusted channel
    /// and no ledger serves nothing.
    pub(crate) trust_ledger: Option<Arc<dyn hodei_catalog::TrustLedger>>,
    /// The egress and the provenance ledger of the remote proxy.
    ///
    /// Optional, and fail-closed: a proxy repository with no plane answers
    /// `501` and the service makes no outbound request.
    pub(crate) proxy_plane: Option<Arc<crate::proxy::ProxyPlane>>,
    /// The route readings of the S3 content store, when the deployment
    /// chose S3. Optional: a filesystem deployment has no S3 counters to
    /// read, and the metrics section then reports `not_configured`
    /// instead of zeros nothing measured.
    pub(crate) s3_observability: Option<Arc<dyn S3Observability>>,
    /// The mirror of the upstream MCP registry (HSP-380): the configured
    /// upstream it reads and the egress client it reads it with.
    ///
    /// Optional, and fail-closed: a deployment that does not declare a
    /// mirror does not mirror, and the surface says so.
    pub(crate) mirror: Option<Arc<crate::mirror::MirrorPlane>>,
    /// The trusted publishers service (HSP-152): the OIDC exchange and the
    /// verifier of the short publisher credentials. Optional and
    /// fail-closed: without it the exchange and the management routes
    /// answer `501` and the publish surface accepts user credentials only.
    pub(crate) publishers: Option<Arc<crate::publishers::PublishersService>>,
    /// The browser login routes (`/auth/login`, `/auth/callback`, HSP-570),
    /// built by `crate::login` when `security.authentication` is declared.
    /// Optional: a deployment without the declaration mounts no login
    /// surface, and the paths answer 404 like any unmounted route.
    pub(crate) login_routes: Option<axum::Router>,
    /// The login-session service behind those routes (HSP-571):
    /// every validation re-resolves the link through the resolver
    /// it was built with (the IAM authority when wired, HSP-572),
    /// which is the revocation source. Optional under the same
    /// conditions as `login_routes`; today the production wiring
    /// always sets both together when login is declared.
    pub(crate) login_sessions: Option<Arc<hodei_authn::SessionService>>,
    /// The IAM administration authority (HSP-572), wired only when
    /// `security.iam_admin_enabled` is declared: it backs the
    /// `/iam-admin/*` endpoints and, when browser login is also
    /// declared, the link resolver login and session validation
    /// resolve through. Absent means no IAM administration surface
    /// is mounted and login resolves no link (deny-all resolver).
    pub(crate) iam_admin: Option<Arc<crate::iam_admin::IamAdminService>>,
    /// The promotion service and the policy it decides with.
    ///
    /// Optional: without it the promotion routes answer `501` and nothing
    /// is ever granted, so a trusted channel stays empty.
    pub(crate) trust_plane: Option<Arc<crate::trust::promotion::TrustPlane>>,
    /// The per-account lifecycle the Policy Studio edits: revisions, head
    /// and events of a policy set (HSP-151).
    ///
    /// Optional and fail-closed: without a durable store there is no
    /// history to edit, and every studio route answers `501`.
    pub(crate) policy_lifecycle: Option<Arc<dyn hodei_trust_policy::LifecycleStore>>,
    /// The policy set the studio points at when a request names none: the
    /// identifier the deployment declares for its trust policy.
    pub(crate) studio_policy_id: String,
    /// The reactive CVE cycle: advisory admission, reevaluation and the
    /// sweep of validity periods (HSP-137).
    ///
    /// Optional, and fail-closed: a deployment without it answers `501`
    /// on the advisory entry and never reevaluates on its own -- a
    /// concession revoked by a CVE is revoked by the promotion path, not
    /// invented here. The embedded profile and the graph profile (HSP-314
    /// F3b-3) each wire their own; a deployment that wires none answers
    /// `501` by construction.
    pub(crate) reactor: Option<Arc<crate::trust::reaction::VulnerabilityReactor>>,
    /// The persisted registry of the operations the administrative
    /// surface starts (reevaluations, tiering plans, placements).
    ///
    /// Optional, and fail-closed: a deployment without it answers `501`
    /// and starts nothing, so an operation whose identity could not be
    /// persisted is never started at all.
    pub(crate) operations: Option<Arc<crate::operations::OperationsAuthority>>,
    /// The investigation of a subject.
    ///
    /// Optional, and fail-closed: a deployment without the evidence and
    /// the graph answers that the investigation is not available, and not
    /// that there is nothing to find -- a 404 would be a lie, and an empty
    /// report would be worse.
    pub(crate) investigation: Option<Arc<dyn crate::investigation::InvestigationPort>>,
    /// Whether the router mounts the investigation routes, with the port
    /// above. Set only by router construction from
    /// `security.investigation_api_enabled`, before its handler state is
    /// cloned: capabilities declare investigations available only when
    /// the port is wired **and** this switch mounts its routes, so the
    /// declaration never promises a route the router did not mount.
    pub(crate) investigation_api_enabled: bool,
    /// The limits of the investigation.
    ///
    /// They are the deployment's, and a request can only narrow them.
    pub(crate) investigation_limits: crate::config::InvestigationConfig,
    /// Deployment limits for external artifact migrations.
    pub(crate) migration_import: crate::config::MigrationImportConfig,
    /// The public address of the deployment.
    ///
    /// It is what the registry tells its clients: the absolute URL of a
    /// package, of a feed and of the token endpoint. It is decided by the
    /// deployment and not by the request, because a request can be
    /// written by anybody.
    pub(crate) public_url: crate::public_url::PublicUrl,
    /// The packslip profile of the deployment: the project it publishes,
    /// the repository where the releases live, and the identities it signs
    /// the lists with.
    ///
    /// A deployment that does not publish packslip releases carries the
    /// disabled profile, and the well-known paths of the profile answer
    /// 404 rather than an empty list.
    pub(crate) packslip: crate::packslip::Profile,
    /// The ring of keys that signs the short-lived URLs of the provider
    /// mirror. Empty by default: a deployment without keys issues none.
    pub(crate) signed_urls: crate::signed_url::SignedUrls,
    /// What this deployment knows about **observed** conformance results:
    /// the build it runs and, when it carries one, the report of the cases
    /// a run observed. Silent until the composition root fills it in: a
    /// deployment that declares neither says nothing about execution, and
    /// the capabilities answer verifies nothing.
    pub(crate) conformance_evidence: crate::handlers::capabilities::ConformanceEvidence,
    /// The registry of the upload sessions.
    ///
    /// It lives here because it is state that **survives a request**: the
    /// protocol of push is by chunks, and between one request and the next
    /// there is a session that has to be remembered. Its identifier is
    /// opaque and its scope is the verified account, so a session of
    /// another account is a session that does not exist.
    pub(crate) uploads: Arc<crate::oci::uploads::UploadRegistry>,
    /// The quota of the deployment: what every account has reserved and
    /// stored.
    ///
    /// It lives here for the same reason the upload registry does: the
    /// reservation of an upload survives its request, and two uploads
    /// that arrive at once must be decided against the **same** state.
    /// A deployment that says nothing about quotas gets the gate of
    /// no limits, which admits everything and is exactly what it said.
    ///
    /// The gate holds the two guarantees apart: the in-memory device
    /// shapes the concurrency and counts the bytes in flight, and the
    /// durable authority (when there is one) decides the stored bytes.
    pub(crate) quota: Arc<crate::quota::QuotaGate>,
    /// The key with which the hub signs the metadata of the system
    /// repositories: apt's `Release.gpg` and yum's `repomd.xml.asc`.
    pub(crate) metadata_signer: Arc<dyn crate::openpgp::MetadataSigning>,
    /// Atomic signed `repodata` snapshots for YUM/DNF group repositories.
    pub(crate) yum_group_snapshots: Arc<
        tokio::sync::RwLock<
            std::collections::HashMap<(String, String), crate::handlers::yum::GroupSnapshotCache>,
        >,
    >,
    /// The largest content this service accepts, in bytes.
    ///
    /// A limit that is not written is a limit that is not enforced, and a
    /// service that accepts a body of any size is a service whose memory
    /// use depends on who is calling.
    pub(crate) max_body_size: usize,
    /// Per-request and global memory/concurrency budget for npm and PyPI
    /// package uploads (HSP-338).
    pub(crate) upload_budget: Arc<crate::upload_budget::UploadBudget>,
    /// Identifies this state composition, not the OS process or a counter reset.
    /// Clones retain it; injected source instances may predate this composition.
    pub(crate) observation_epoch: uuid::Uuid,
    /// The clock and the identifier generator the security trail uses.
    ///
    /// They are seams: the production wiring reads the machine, and a test
    /// pins them so that the trail it compares is reproducible.
    pub(crate) identity: Identity,
    /// Whether the admin surface has an injected credential verifier and a
    /// non-default authorizer. The gate keeps the surface closed otherwise.
    admin_authenticator_configured: bool,
    admin_authorizer_configured: bool,
}

impl AppState {
    /// Create a new application state with all ports
    ///
    /// This method is called during application bootstrap after the
    /// composition root has assembled all use cases.
    ///
    /// # Arguments
    ///
    /// * `schema_version` - The active schema version identifier
    /// * `register_entity_type` - Port for registering entity types
    /// * `register_action_type` - Port for registering action types
    /// * `build_schema` - Port for building schemas
    /// * `load_schema` - Port for loading schemas
    /// * `validate_policy` - Port for validating policies
    /// * `evaluate_policies` - Port for evaluating policies
    /// * `playground_evaluate` - Port for playground evaluation
    /// * `register_iam_schema` - Port for IAM schema registration
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use hodei_artifacts::app_state::AppState;
    /// use hodei_artifacts::composition_root::CompositionRoot;
    ///
    /// let root = CompositionRoot::production(schema_storage);
    ///
    /// let app_state = AppState::new(
    ///     "v1.0.0".to_string(),
    ///     root.policy_ports.register_entity_type,
    ///     root.policy_ports.register_action_type,
    ///     root.policy_ports.build_schema,
    ///     root.policy_ports.load_schema,
    ///     root.policy_ports.validate_policy,
    ///     root.policy_ports.evaluate_policies,
    ///     root.policy_ports.playground_evaluate,
    ///     root.iam_ports.register_iam_schema,
    ///     // ... the rest of the ports ...
    /// );
    /// ```
    #[allow(clippy::too_many_arguments, dead_code)]
    pub fn new(
        schema_version: String,
        register_entity_type: Arc<dyn RegisterEntityTypePort>,
        register_action_type: Arc<dyn RegisterActionTypePort>,
        build_schema: Arc<dyn BuildSchemaPort>,
        load_schema: Arc<dyn LoadSchemaPort>,
        validate_policy: Arc<dyn ValidatePolicyPort>,
        evaluate_policies: Arc<dyn EvaluatePoliciesPort>,
        playground_evaluate: Arc<dyn PlaygroundEvaluatePort>,
        register_iam_schema: Arc<dyn RegisterIamSchemaPort>,
        create_policy: Arc<dyn hodei_iam::features::create_policy::ports::CreatePolicyUseCasePort>,
        get_policy: Arc<dyn hodei_iam::features::get_policy::ports::PolicyReader>,
        list_policies: Arc<dyn hodei_iam::features::list_policies::ports::PolicyLister>,
        update_policy: Arc<dyn hodei_iam::features::update_policy::ports::UpdatePolicyPort>,
        delete_policy: Arc<dyn hodei_iam::features::delete_policy::ports::DeletePolicyPort>,
        evaluate_iam_policies: Arc<
            dyn hodei_iam::features::evaluate_iam_policies::ports::EvaluateIamPoliciesPort,
        >,
        authorization: Arc<dyn AuthorizerPort>,
        authenticator: Arc<dyn PrincipalAuthenticator>,
        audit_sink: Arc<dyn AuditSink>,
        identity: Identity,
    ) -> Self {
        let authorize_resource = Arc::new(AuthorizeResourceUseCase::new(authorization.clone()));
        Self {
            schema_version,
            observation_epoch: uuid::Uuid::new_v4(),
            register_entity_type,
            register_action_type,
            build_schema,
            load_schema,
            validate_policy,
            evaluate_policies,
            playground_evaluate,
            register_iam_schema,
            create_policy,
            get_policy,
            list_policies,
            update_policy,
            delete_policy,
            evaluate_iam_policies,
            authorization,
            authorize_resource,
            authenticator,
            credential_expiry: None,
            evidence_reader: Arc::new(EmptyEvidenceReader),
            receipt_ingestor: None,
            knowledge: None,
            receipt_limits: crate::execution_receipt::ReceiptLimits::default(),
            risk_facts: Arc::new(crate::risk_facts::UnmeasuredRiskFacts),
            audit_sink,
            audit_outbox: None,
            catalog_reader: None,
            catalog_writer: None,
            catalog_search: None,
            apt_snapshot_store: None,
            rpm_snapshot_store: None,
            content_store: None,
            content_routes_enabled: false,
            verified_spool_dir: None,
            manifest_authority: None,
            manifest_route: crate::manifest_route::ManifestRoute::off(),
            readiness: Arc::new(crate::readiness::NothingRequired),
            gc: None,
            scrub: None,
            repairer: None,
            migrator: None,
            relocator: None,
            tiering: None,
            usage: Arc::new(crate::tiering::UsageObservations::default()),
            passport_verifier: None,
            mirror_metadata: None,
            trust_ledger: None,
            proxy_plane: None,
            s3_observability: None,
            mirror: None,
            publishers: None,
            login_routes: None,
            login_sessions: None,
            iam_admin: None,
            trust_plane: None,
            policy_lifecycle: None,
            studio_policy_id: "default".to_string(),
            reactor: None,
            operations: None,
            uploads: Arc::new(crate::oci::uploads::UploadRegistry::default()),
            quota: Arc::new(crate::quota::QuotaGate::shaping(
                crate::quota::QuotaLimits::default(),
            )),
            metadata_signer: Arc::new(crate::openpgp::bootstrap_signer()),
            yum_group_snapshots: Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            )),
            max_body_size: 10 * 1024 * 1024,
            upload_budget: Arc::new(crate::upload_budget::UploadBudget::for_body_limit(
                10 * 1024 * 1024,
            )),
            identity,
            admin_authenticator_configured: true,
            admin_authorizer_configured: true,
            investigation: None,
            investigation_api_enabled: false,
            investigation_limits: crate::config::InvestigationConfig::default(),
            migration_import: crate::config::MigrationImportConfig::default(),
            public_url: crate::public_url::PublicUrl::default(),
            packslip: crate::packslip::Profile::disabled(),
            signed_urls: crate::signed_url::SignedUrls::unconfigured(),
            // Silent until the composition root reads the environment:
            // a state built by hand (a test, a binary that composes its
            // own) says nothing about execution, and the capabilities
            // answer verifies nothing.
            conformance_evidence: crate::handlers::capabilities::ConformanceEvidence::default(),
        }
    }

    /// Create AppState from a CompositionRoot
    ///
    /// This is a convenience method that extracts all ports from the
    /// composition root and creates an AppState.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use hodei_artifacts::composition_root::CompositionRoot;
    ///
    /// let root = CompositionRoot::production(schema_storage);
    /// let app_state = AppState::from_composition_root("v1.0.0".to_string(), root);
    /// ```
    pub fn from_composition_root(schema_version: String, root: CompositionRoot) -> Self {
        let authorization = root.authorization;
        let authenticate = Arc::new(DenyAllAuthenticator);
        let audit_sink = Arc::new(TracingAuditSink);
        Self {
            schema_version,
            observation_epoch: uuid::Uuid::new_v4(),
            register_entity_type: root.policy_ports.register_entity_type,
            register_action_type: root.policy_ports.register_action_type,
            build_schema: root.policy_ports.build_schema,
            load_schema: root.policy_ports.load_schema,
            validate_policy: root.policy_ports.validate_policy,
            evaluate_policies: root.policy_ports.evaluate_policies,
            playground_evaluate: root.policy_ports.playground_evaluate,
            register_iam_schema: root.iam_ports.register_iam_schema,
            create_policy: root.iam_ports.create_policy,
            get_policy: root.iam_ports.get_policy,
            list_policies: root.iam_ports.list_policies,
            update_policy: root.iam_ports.update_policy,
            delete_policy: root.iam_ports.delete_policy,
            evaluate_iam_policies: root.iam_ports.evaluate_iam_policies,
            authorize_resource: Arc::new(AuthorizeResourceUseCase::new(authorization.clone())),
            authorization,
            authenticator: authenticate,
            credential_expiry: None,
            evidence_reader: Arc::new(EmptyEvidenceReader),
            receipt_ingestor: None,
            knowledge: None,
            receipt_limits: crate::execution_receipt::ReceiptLimits::default(),
            risk_facts: Arc::new(crate::risk_facts::UnmeasuredRiskFacts),
            audit_sink,
            audit_outbox: None,
            catalog_reader: None,
            catalog_writer: None,
            catalog_search: None,
            apt_snapshot_store: None,
            rpm_snapshot_store: None,
            content_store: None,
            content_routes_enabled: false,
            verified_spool_dir: None,
            manifest_authority: None,
            manifest_route: crate::manifest_route::ManifestRoute::off(),
            readiness: Arc::new(crate::readiness::NothingRequired),
            gc: None,
            scrub: None,
            repairer: None,
            migrator: None,
            relocator: None,
            tiering: None,
            usage: Arc::new(crate::tiering::UsageObservations::default()),
            passport_verifier: None,
            mirror_metadata: None,
            trust_ledger: None,
            proxy_plane: None,
            s3_observability: None,
            mirror: None,
            publishers: None,
            login_routes: None,
            login_sessions: None,
            iam_admin: None,
            trust_plane: None,
            policy_lifecycle: None,
            studio_policy_id: "default".to_string(),
            reactor: None,
            operations: None,
            uploads: Arc::new(crate::oci::uploads::UploadRegistry::default()),
            quota: Arc::new(crate::quota::QuotaGate::shaping(
                crate::quota::QuotaLimits::default(),
            )),
            metadata_signer: Arc::new(crate::openpgp::bootstrap_signer()),
            yum_group_snapshots: Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            )),
            max_body_size: 10 * 1024 * 1024,
            upload_budget: Arc::new(crate::upload_budget::UploadBudget::for_body_limit(
                10 * 1024 * 1024,
            )),
            identity: Identity::system(),
            admin_authenticator_configured: false,
            admin_authorizer_configured: false,
            investigation: None,
            investigation_api_enabled: false,
            investigation_limits: crate::config::InvestigationConfig::default(),
            migration_import: crate::config::MigrationImportConfig::default(),
            public_url: crate::public_url::PublicUrl::default(),
            packslip: crate::packslip::Profile::disabled(),
            signed_urls: crate::signed_url::SignedUrls::unconfigured(),
            // Silent until the composition root reads the environment:
            // a state built by hand (a test, a binary that composes its
            // own) says nothing about execution, and the capabilities
            // answer verifies nothing.
            conformance_evidence: crate::handlers::capabilities::ConformanceEvidence::default(),
        }
    }

    /// Whether admin routes can authenticate and authorize requests.
    pub fn admin_surface_ready(&self) -> bool {
        self.admin_authenticator_configured && self.admin_authorizer_configured
    }

    /// Replace the authorization port and rebuild the use case.
    pub fn with_authorization(mut self, authorization: Arc<dyn AuthorizerPort>) -> Self {
        self.authorize_resource = Arc::new(AuthorizeResourceUseCase::new(authorization.clone()));
        self.authorization = authorization;
        self.admin_authorizer_configured = true;
        self
    }

    /// Inject a store implementing both repository ports (durable adapter).
    /// Replace the reader of the accepted evidence.
    pub fn with_evidence_store(mut self, store: Arc<dyn EvidenceReader>) -> Self {
        self.evidence_reader = store;
        self
    }

    /// Bound the admission of execution receipts.
    pub fn with_receipt_limits(mut self, limits: crate::execution_receipt::ReceiptLimits) -> Self {
        self.receipt_limits = limits;
        self
    }

    /// Wire the admission of execution receipts.
    pub fn with_receipt_ingestor(
        mut self,
        ingestor: Arc<crate::execution_receipt::ReceiptIngestor>,
    ) -> Self {
        self.receipt_ingestor = Some(ingestor);
        self
    }

    /// Wire the stores of the knowledge surface.
    pub fn with_knowledge(
        mut self,
        stores: Arc<crate::handlers::knowledge::KnowledgeStores>,
    ) -> Self {
        self.knowledge = Some(stores);
        self
    }

    /// Wire the investigation of a subject.
    pub fn with_investigation(
        mut self,
        investigation: Arc<dyn crate::investigation::InvestigationPort>,
    ) -> Self {
        self.investigation = Some(investigation);
        self
    }

    /// Set operator limits for external artifact migrations.
    pub fn with_migration_import(mut self, limits: crate::config::MigrationImportConfig) -> Self {
        self.migration_import = limits;
        self
    }

    /// Set the limits of the investigation.
    pub fn with_investigation_limits(mut self, limits: crate::config::InvestigationConfig) -> Self {
        self.investigation_limits = limits;
        self
    }

    /// Set the ring of keys that signs short-lived URLs.
    pub fn with_signed_urls(mut self, signed_urls: crate::signed_url::SignedUrls) -> Self {
        self.signed_urls = signed_urls;
        self
    }

    /// Set what this deployment knows about observed conformance results.
    ///
    /// The production composition root reads the environment
    /// (`HODEI_DEPLOYMENT_COMMIT`, `HODEI_CONFORMANCE_REPORT`) and wires
    /// what it read through this builder; a test pins the evidence here
    /// too, instead of exporting variables.
    pub fn with_conformance_evidence(
        mut self,
        evidence: crate::handlers::capabilities::ConformanceEvidence,
    ) -> Self {
        self.conformance_evidence = evidence;
        self
    }

    /// Set the public address of the deployment.
    pub fn with_public_url(mut self, public_url: crate::public_url::PublicUrl) -> Self {
        self.public_url = public_url;
        self
    }

    /// The packslip profile of the deployment.
    pub fn with_packslip(mut self, packslip: crate::packslip::Profile) -> Self {
        self.packslip = packslip;
        self
    }

    /// The reader of the accepted evidence the capsule is assembled from.
    pub fn evidence_reader(&self) -> Arc<dyn EvidenceReader> {
        self.evidence_reader.clone()
    }

    /// The stores of the knowledge surface, when the deployment wired
    /// them.
    pub fn knowledge(&self) -> Option<Arc<crate::handlers::knowledge::KnowledgeStores>> {
        self.knowledge.clone()
    }

    /// The reader of the risk facts the promotion decides with.
    pub fn risk_facts_reader(&self) -> Arc<dyn hodei_risk_storage::subject_risk::RiskFactsReader> {
        self.risk_facts.clone()
    }

    /// Set the reader of the risk facts, once the deployment has an
    /// impact graph to read them from.
    pub fn with_risk_facts(
        mut self,
        risk_facts: Arc<dyn hodei_risk_storage::subject_risk::RiskFactsReader>,
    ) -> Self {
        self.risk_facts = risk_facts;
        self
    }

    /// Inject an audit sink (tracing by default).
    pub fn with_audit_sink(mut self, audit_sink: Arc<dyn AuditSink>) -> Self {
        self.audit_sink = audit_sink;
        self
    }

    /// Inject the durable audit outbox the composition already drains.
    ///
    /// The handle is the composition's own: whoever wires the delivery
    /// worker hands the same Arc here, so the history read and the
    /// delivery look at one store. A state built without it keeps the
    /// audit surface closed with an honest unavailable.
    pub fn with_audit_outbox(mut self, audit_outbox: Arc<dyn hodei_audit::AuditOutbox>) -> Self {
        self.audit_outbox = Some(audit_outbox);
        self
    }

    /// Inject the catalog.
    ///
    /// The reader and the writer are the same store: the catalog is one
    /// thing that is read and written, and splitting it into two objects
    /// that do not share state would invent a catalog that does not exist.
    pub fn with_catalog(
        mut self,
        reader: Arc<dyn CatalogReader>,
        writer: Arc<dyn CatalogWriter>,
    ) -> Self {
        self.catalog_reader = Some(reader);
        self.catalog_writer = Some(writer);
        self
    }

    /// Inject the search of the catalog.
    ///
    /// It is a port of its own and not a method of the reader: "what is
    /// there?" and "what is at this path?" are different questions, with
    /// different bounds and different pages.
    pub fn with_catalog_search(mut self, searcher: Arc<dyn CatalogSearch>) -> Self {
        self.catalog_search = Some(searcher);
        self
    }

    /// Inject the signer used for repository metadata.
    pub fn with_metadata_signer(
        mut self,
        signer: Arc<dyn crate::openpgp::MetadataSigning>,
    ) -> Self {
        self.metadata_signer = signer;
        self
    }

    /// Inject durable storage for immutable APT group generations.
    pub fn with_apt_snapshot_store(mut self, store: Arc<dyn AptSnapshotStore>) -> Self {
        self.apt_snapshot_store = Some(store);
        self
    }

    /// Close APT group snapshot storage so APT group operations fail closed.
    pub fn without_apt_snapshot_store(mut self) -> Self {
        self.apt_snapshot_store = None;
        self
    }

    /// Inject durable storage for verified RPM proxy generations.
    pub fn with_rpm_snapshot_store(mut self, store: Arc<dyn RpmSnapshotStore>) -> Self {
        self.rpm_snapshot_store = Some(store);
        self
    }

    /// Close RPM proxy snapshot storage so RPM proxy operations fail closed.
    pub fn without_rpm_snapshot_store(mut self) -> Self {
        self.rpm_snapshot_store = None;
        self
    }

    /// Inject the promotion service.
    pub fn with_trust_plane(mut self, plane: Arc<crate::trust::promotion::TrustPlane>) -> Self {
        self.trust_plane = Some(plane);
        self
    }

    /// Inject the lifecycle the Policy Studio edits, with the policy set a
    /// request defaults to when it names none.
    pub fn with_policy_studio(
        mut self,
        lifecycle: Arc<dyn hodei_trust_policy::LifecycleStore>,
        policy_id: impl Into<String>,
    ) -> Self {
        self.policy_lifecycle = Some(lifecycle);
        self.studio_policy_id = policy_id.into();
        self
    }

    /// Close the Policy Studio: every studio route answers `501` again.
    pub fn without_policy_studio(mut self) -> Self {
        self.policy_lifecycle = None;
        self
    }

    /// Inject the reactive cycle of the CVE.
    pub fn with_reactor(
        mut self,
        reactor: Arc<crate::trust::reaction::VulnerabilityReactor>,
    ) -> Self {
        self.reactor = Some(reactor);
        self
    }

    /// Inject the persisted registry of the operations the surface
    /// starts.
    pub fn with_operations(
        mut self,
        operations: Arc<crate::operations::OperationsAuthority>,
    ) -> Self {
        self.operations = Some(operations);
        self
    }

    /// Inject the ledger of trust grants.
    pub fn with_trust_ledger(mut self, ledger: Arc<dyn hodei_catalog::TrustLedger>) -> Self {
        self.trust_ledger = Some(ledger);
        self
    }

    /// Close the trust grant ledger so trusted-channel operations fail closed.
    pub fn without_trust_ledger(mut self) -> Self {
        self.trust_ledger = None;
        self
    }

    /// Inject the egress and provenance ledger of the remote proxy.
    pub fn with_proxy_plane(mut self, plane: Arc<crate::proxy::ProxyPlane>) -> Self {
        self.proxy_plane = Some(plane);
        self
    }

    /// Close the proxy plane so proxy operations fail closed.
    pub fn without_proxy_plane(mut self) -> Self {
        self.proxy_plane = None;
        self
    }

    /// Inject the route readings of the S3 content store, so the metrics
    /// endpoint publishes them. Optional and fail-closed the other way
    /// around: a deployment whose content store is not S3 carries none,
    /// and the metrics section says `not_configured` -- it never
    /// publishes zero counters nothing measured.
    pub fn with_s3_observability(
        mut self,
        observability: Arc<dyn crate::app_state::S3Observability>,
    ) -> Self {
        self.s3_observability = Some(observability);
        self
    }

    /// Inject the plane of the mirror of the upstream MCP registry (HSP-380).
    ///
    /// Optional and fail-closed: without it the mirror does not exist, and
    /// the surface that would mirror answers that it is not available
    /// instead of mirroring nothing and saying it did.
    pub fn with_mirror(mut self, plane: Arc<crate::mirror::MirrorPlane>) -> Self {
        self.mirror = Some(plane);
        self
    }

    /// Close the mirror so its operations fail closed.
    pub fn without_mirror(mut self) -> Self {
        self.mirror = None;
        self
    }

    /// Mount the browser login routes built by `crate::login` (HSP-570).
    pub fn with_login_routes(mut self, routes: axum::Router) -> Self {
        self.login_routes = Some(routes);
        self
    }

    /// Attach the login-session service built alongside those routes
    /// (HSP-571), so administrative revocation has one handle to call.
    pub fn with_login_sessions(mut self, sessions: Arc<hodei_authn::SessionService>) -> Self {
        self.login_sessions = Some(sessions);
        self
    }

    /// Attach the IAM administration authority (HSP-572): mounts
    /// the `/iam-admin/*` endpoints and, when login is wired with
    /// it, becomes the login/session link authority.
    pub fn with_iam_admin(mut self, service: Arc<crate::iam_admin::IamAdminService>) -> Self {
        self.iam_admin = Some(service);
        self
    }

    /// The IAM administration service, when this deployment wired it.
    pub fn iam_admin(&self) -> Option<Arc<crate::iam_admin::IamAdminService>> {
        self.iam_admin.clone()
    }

    /// The login-session service, when browser login is wired.
    pub fn login_sessions(&self) -> Option<Arc<hodei_authn::SessionService>> {
        self.login_sessions.clone()
    }

    /// Wire the trusted publishers service (HSP-152).
    pub fn with_publishers(
        mut self,
        publishers: Arc<crate::publishers::PublishersService>,
    ) -> Self {
        self.publishers = Some(publishers);
        self
    }

    /// Inject the garbage collection of the store of content.
    pub fn with_gc(mut self, gc: Arc<crate::gc::GcService>) -> Self {
        self.gc = Some(gc);
        self
    }

    /// Inject the integrity scrub of the registry.
    pub fn with_scrub(mut self, scrub: Arc<crate::recovery::Scrubber>) -> Self {
        self.scrub = Some(scrub);
        self
    }

    /// Inject the self-healing of one blob (HSP-164).
    pub fn with_repairer(mut self, repairer: Arc<crate::recovery::Repairer>) -> Self {
        self.repairer = Some(repairer);
        self
    }

    /// Inject the trust passport verifier with the operator's pinned roots.
    pub fn with_passport_verifier(
        mut self,
        verifier: Arc<crate::passport_verify::PassportVerifier>,
    ) -> Self {
        self.passport_verifier = Some(verifier);
        self
    }

    /// Inject the verified migration of blobs (HSP-163).
    pub fn with_migrator(mut self, migrator: Arc<crate::recovery::Migrator>) -> Self {
        self.migrator = Some(migrator);
        self
    }

    /// Inject the relocation of reads between stores (HSP-325).
    pub fn with_relocator(mut self, relocator: Arc<crate::recovery::Relocator>) -> Self {
        self.relocator = Some(relocator);
        self
    }

    /// Inject the read-only tiering advisor (HSP-326).
    pub fn with_tiering(mut self, advisor: Arc<crate::tiering::TieringAdvisor>) -> Self {
        self.tiering = Some(advisor);
        self
    }

    /// Inject the ledger of accepted mirror metadata (HSP-167).
    pub fn with_mirror_metadata(
        mut self,
        ledger: Arc<dyn crate::proxy::metadata_guard::MirrorMetadataLedger>,
    ) -> Self {
        self.mirror_metadata = Some(ledger);
        self
    }

    /// Inject the store of content by digest.
    pub fn with_content_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.content_store = Some(store);
        self
    }

    /// Inject where the verified reads keep their private spool (HSP-405):
    /// the bootstrap puts it under the content root the deployment
    /// already owns, so the spool lives where the disk is already
    /// counted. Without this wiring, verified serving answers the named
    /// `VerifiedSpoolUnwired` refusal -- it never falls back.
    pub fn with_verified_spool_dir(mut self, spool_dir: std::path::PathBuf) -> Self {
        self.verified_spool_dir = Some(spool_dir);
        self
    }

    /// Inject the authority of the per-fragment evidence.
    ///
    /// Without it the serving path keeps the strict route: the evidence
    /// of a content would have nothing to authenticate itself against.
    pub fn with_manifest_authority(mut self, authority: Arc<dyn ManifestAuthority>) -> Self {
        self.manifest_authority = Some(authority);
        self
    }

    /// Inject the opt-in of the per-fragment route.
    pub(crate) fn with_manifest_route(
        mut self,
        route: crate::manifest_route::ManifestRoute,
    ) -> Self {
        self.manifest_route = route;
        self
    }

    /// The deployment's readiness probe.
    ///
    /// Injected by the bootstrap, which is where it is decided which
    /// dependencies the active profile requires.
    pub fn with_readiness(mut self, probe: Arc<dyn crate::readiness::ReadinessProbe>) -> Self {
        self.readiness = probe;
        self
    }

    /// Replace the registry of the upload sessions.
    ///
    /// The registry is what remembers a chunked upload between requests,
    /// and its limits --how long a session lives and how many can be
    /// alive at once-- are a decision of the deployment, not of the code.
    pub fn with_uploads(mut self, uploads: Arc<crate::oci::uploads::UploadRegistry>) -> Self {
        self.uploads = uploads;
        self
    }

    /// Set the quotas of the deployment, without a durable authority.
    ///
    /// The limits are the deployment's decision, said in configuration;
    /// the gate is shared by every request and every session, because a
    /// quota decided per request would be a quota with a race. Without
    /// an authority the stored bytes are not accounted durably, and a
    /// deployment that promises them does not serve (see
    /// [`crate::quota::the_stored_bytes_promise`]).
    pub fn with_quota(mut self, limits: crate::quota::QuotaLimits) -> Self {
        self.quota = Arc::new(crate::quota::QuotaGate::shaping(limits));
        self
    }

    /// Set the quotas of the deployment and the authority that keeps the
    /// promise about the stored bytes.
    ///
    /// The authority is the ONE authority of the stored bytes of every
    /// account: it outlives the process and every replica of the
    /// deployment shares it, so the limit means the same thing in every
    /// one of them.
    pub fn with_quota_authority(
        mut self,
        limits: crate::quota::QuotaLimits,
        authority: Arc<dyn crate::quota::StoredBytesAuthority>,
    ) -> Self {
        self.quota = Arc::new(crate::quota::QuotaGate::durable(limits, authority));
        self
    }

    /// The largest content this service accepts.
    pub fn with_body_limit(mut self, limit: usize) -> Self {
        self.max_body_size = limit;
        self.upload_budget = Arc::new(self.upload_budget.with_payload_limit(limit));
        self
    }

    /// Set the package upload memory and concurrency budget (HSP-338).
    pub fn with_upload_budget(mut self, budget: crate::upload_budget::UploadBudget) -> Self {
        self.upload_budget = Arc::new(budget);
        self
    }

    /// Replace the clock and the identifier generator the security trail
    /// uses.
    ///
    /// A test that pins them gets the same moment and the same identifiers on
    /// every execution, and the trail it compares becomes a fact instead of a
    /// recollection.
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// Replace only the credential verifier.
    ///
    /// Replacing the verifier also drops any verified-expiry source wired
    /// for the previous one: an expiration is only meaningful from the
    /// authenticator that verified the credential, so it has to be wired
    /// again explicitly with [`Self::with_credential_expiry`].
    pub fn with_authenticator(mut self, authenticator: Arc<dyn PrincipalAuthenticator>) -> Self {
        self.authenticator = authenticator;
        self.credential_expiry = None;
        self.admin_authenticator_configured = true;
        self
    }

    /// Wire the source of verified credential expirations.
    ///
    /// Call it with the very authenticator that [`Self::with_authenticator`]
    /// installed, when that authenticator can contribute verified
    /// expirations (the house JWT authenticator does).
    pub fn with_credential_expiry(
        mut self,
        credential_expiry: Arc<dyn crate::auth::CredentialExpiry>,
    ) -> Self {
        self.credential_expiry = Some(credential_expiry);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hodei_policies::build_schema::error::BuildSchemaError;
    use hodei_policies::build_schema::ports::SchemaStoragePort;
    use kernel::Hrn;

    #[derive(Clone)]
    struct StubSchemaStorage;

    #[async_trait]
    impl SchemaStoragePort for StubSchemaStorage {
        async fn save_schema(
            &self,
            _schema_json: String,
            _version: Option<String>,
        ) -> Result<String, BuildSchemaError> {
            Ok("stub".to_string())
        }

        async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
            Ok(None)
        }

        async fn get_schema_by_version(
            &self,
            _version: &str,
        ) -> Result<Option<String>, BuildSchemaError> {
            Ok(None)
        }

        async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
            Ok(false)
        }

        async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
            Ok(vec![])
        }
    }

    struct StubPolicyAdapter;

    #[async_trait]
    impl hodei_iam::features::create_policy::ports::CreatePolicyPort for StubPolicyAdapter {
        async fn create(
            &self,
            _command: hodei_iam::features::create_policy::dto::CreatePolicyCommand,
        ) -> Result<
            hodei_iam::features::create_policy::dto::CreatedPolicy,
            hodei_iam::features::create_policy::error::CreatePolicyError,
        > {
            Err(
                hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::get_policy::ports::PolicyReader for StubPolicyAdapter {
        async fn get_by_hrn(
            &self,
            _hrn: &Hrn,
        ) -> Result<
            hodei_iam::features::get_policy::dto::PolicyView,
            hodei_iam::features::get_policy::error::GetPolicyError,
        > {
            Err(
                hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::list_policies::ports::PolicyLister for StubPolicyAdapter {
        async fn list(
            &self,
            _query: hodei_iam::features::list_policies::dto::ListPoliciesQuery,
        ) -> Result<
            hodei_iam::features::list_policies::dto::ListPoliciesResponse,
            hodei_iam::features::list_policies::error::ListPoliciesError,
        > {
            Ok(
                hodei_iam::features::list_policies::dto::ListPoliciesResponse {
                    policies: vec![],
                    total_count: 0,
                    has_next_page: false,
                    has_previous_page: false,
                },
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::update_policy::ports::UpdatePolicyPort for StubPolicyAdapter {
        async fn update(
            &self,
            _command: hodei_iam::features::update_policy::dto::UpdatePolicyCommand,
        ) -> Result<
            hodei_iam::features::update_policy::dto::PolicyView,
            hodei_iam::features::update_policy::error::UpdatePolicyError,
        > {
            Err(
                hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::delete_policy::ports::DeletePolicyPort for StubPolicyAdapter {
        async fn delete(
            &self,
            _policy_id: &str,
        ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
            Ok(())
        }
    }

    #[async_trait]
    impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort for StubPolicyAdapter {
        async fn get_effective_policies(
            &self,
            _principal_hrn: &Hrn,
        ) -> Result<
            kernel::domain::policy::HodeiPolicySet,
            hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
        > {
            Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
        }
    }

    fn base_state() -> AppState {
        let root =
            CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
        AppState::from_composition_root("test".to_string(), root)
    }

    fn jwt(secret: &[u8]) -> crate::auth::JwtAuthenticator {
        crate::auth::JwtAuthenticator::from_secret(
            secret,
            "https://issuer.example".to_string(),
            "hodei-artifacts".to_string(),
        )
        .expect("a valid secret")
    }

    /// Replacing the verifier drops the verified-expiry source wired for
    /// the previous one: an expiration is only meaningful from the
    /// authenticator that verified the credential, so a source from
    /// another verifier must not survive the swap. Without a source the
    /// token exchange refuses with 503 instead of declaring a lifetime
    /// derived from a stale verifier (see the `oci::token` tests).
    #[test]
    fn replacing_the_authenticator_drops_the_previous_credential_expiry() {
        let secret_a: &[u8] = b"0123456789abcdef0123456789abcdef";
        let secret_b: &[u8] = b"fedcba9876543210fedcba9876543210";
        let state = base_state()
            .with_authenticator(Arc::new(jwt(secret_a)))
            .with_credential_expiry(Arc::new(jwt(secret_a)));
        assert!(state.credential_expiry.is_some());

        let state = state.with_authenticator(Arc::new(jwt(secret_b)));
        assert!(
            state.credential_expiry.is_none(),
            "the expiry source of the previous verifier must not survive the swap"
        );

        let state = state.with_credential_expiry(Arc::new(jwt(secret_b)));
        assert!(state.credential_expiry.is_some());
    }
}
