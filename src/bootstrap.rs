//! Bootstrap module for Hodei Artifacts API
//!
//! This module handles the initialization of the application, including:
//! - Dgraph profile assembly (the single authority of the metadata)
//! - Infrastructure adapter creation
//! - Use case composition via CompositionRoot
//! - Optional IAM schema registration

use crate::app_state::AppState;
use crate::auth::JwtAuthenticator;
use crate::authorization::SharedAuthorizer;
use crate::config::AppConfig;
use cedar_policy::{Entities, Schema};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_hub::blob::FileBlobStore;
use std::fs;

use hodei_iam::register_iam_schema::dto::{RegisterIamSchemaCommand, RegisterIamSchemaResult};
use hodei_policies::build_schema::ports::{AUTHORIZATION_BUNDLE_SCHEMA_ID, SchemaStoragePort};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Configuration for the bootstrap process
#[derive(Debug, Clone)]
pub struct BootstrapConfig {
    /// Whether to register the IAM schema on startup
    pub register_iam_schema: bool,
    /// Optional schema version to use
    pub schema_version: Option<String>,
    /// Whether to validate schemas during registration
    pub validate_schemas: bool,
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        Self {
            register_iam_schema: true,
            schema_version: Some("v1.0.0".to_string()),
            validate_schemas: true,
        }
    }
}

/// Bootstrap error types
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("Failed to connect to database: {0}")]
    DatabaseConnection(String),

    #[error("Failed to initialize namespace/database: {0}")]
    Initialization(String),

    #[error("Failed to register IAM schema: {0}")]
    SchemaRegistration(String),

    #[error("Invalid production security configuration: {0}")]
    Security(String),
}

/// Bootstrap the application with the given configuration
///
/// This function:
/// 1. Validates configuration and fails explicitly on any issues
/// 2. Refuses a configuration that does not declare the `[graph]` authority
/// 3. Assembles the Dgraph profile (stores, use cases, content store)
/// 4. Optionally registers the IAM schema
/// 5. Returns the configured AppState ready for Axum
pub async fn bootstrap(
    config: &AppConfig,
    bootstrap_config: BootstrapConfig,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    info!("🚀 Starting Hodei Artifacts API bootstrap");

    // A configuration without `[graph]` is the retired embedded profile: it
    // is refused with the way out before anything is validated or touched
    // (not even the content path is created); there is no other profile to
    // fall back to.
    if config.graph.is_none() {
        return Err(crate::config::GRAPH_PROFILE_REQUIRED.to_string().into());
    }

    // Step 0: Validate configuration and fail explicitly on any issues
    info!("🔍 Validating application configuration");
    config
        .security
        .validate_production_auth()
        .map_err(|error| BootstrapError::Security(error.to_string()))?;
    config
        .migration_import
        .validate()
        .map_err(|error| BootstrapError::Initialization(error.to_string()))?;
    info!("✅ Configuration validation passed");
    // The storage preflight is separate from the validation on purpose: the
    // validation looks at the configuration and cannot fail because of the
    // machine, while the preflight looks at the machine and says so when it
    // is the machine that is wrong.
    config
        .preflight_storage()
        .map_err(|error| BootstrapError::Initialization(format!("storage preflight: {error}")))?;
    // The console is checked in the same spirit as the storage: a
    // deployment that declares a console and does not have one stops
    // instead of answering an API without an interface and calling it a
    // deployment.
    config
        .console
        .preflight()
        .map_err(|error| BootstrapError::Initialization(format!("console preflight: {error}")))?;

    // Step 1: the profile. The graph is the only authority of the metadata
    // (HSP-209, HSP-314 F4).
    info!("📦 Initializing infrastructure adapters");
    bootstrap_graph_profile(config, bootstrap_config).await
}

/// Build the store of content the configuration names and clean the staging
/// an interrupted upload left behind.
///
/// The boot goes through
/// here so the bytes live in exactly one place and the cleanup rules are
/// decided once: the directory backend removes the files no one is writing;
/// the object store aborts the multipart uploads whose last part is older
/// than the margin, and drops the completed-but-never-published staging
/// objects (HSP-139: an incomplete multipart is invisible to `list_blobs`
/// but not free -- it is billed and it is the one piece of garbage the
/// bucket would never reclaim).
///
/// The staging of a write **in progress** is not touched: a locked file is
/// not removed, and an upload whose last part is younger than the margin
/// stays alone. The age is only the margin of prudence, not the criterion:
/// an old upload that is still being written is a live upload, and taking
/// it away breaks it.
///
/// And a staging that could not be removed is not a reason to not start: it
/// is a problem of disk or of the object store, and the service has work to
/// do.
async fn open_content_store(
    config: &AppConfig,
    upload_budget: &crate::upload_budget::UploadBudget,
) -> Result<
    (
        Arc<dyn hodei_hub::blob::BlobStore>,
        crate::readiness::ContentCheck,
        Option<Arc<dyn crate::app_state::S3Observability>>,
    ),
    BootstrapError,
> {
    let (chosen, content_check) = the_content_store(config, upload_budget).await?;
    let content: Arc<dyn hodei_hub::blob::BlobStore> = chosen.as_blob();
    // The S3 store's route readings travel next to the erased content
    // store: the metrics endpoint reads them through the port while the
    // rest of the service keeps its single `BlobStore` view. A
    // filesystem deployment carries no handle, and the metrics section
    // reports `not_configured` instead of counters nothing measured.
    let s3_observability: Option<Arc<dyn crate::app_state::S3Observability>> = match &chosen {
        ChosenContentStore::S3(store) => Some(store.clone()),
        ChosenContentStore::Filesystem(_) => None,
    };
    let margin = Duration::from_secs(the_staging_margin_secs(config));
    let cleanup = match chosen {
        ChosenContentStore::Filesystem(ref directory) => directory.clean_expired_staging(margin),
        ChosenContentStore::S3(ref store) => store.clean_staging(margin).await,
    };
    match cleanup {
        Ok(cleanup) => {
            if cleanup.removed > 0 {
                warn!(
                    removed = cleanup.removed,
                    "the staging of interrupted uploads was removed at the boot"
                );
            }
            if cleanup.alive > 0 {
                info!(
                    alive = cleanup.alive,
                    "the staging of the uploads in progress was left alone at the boot"
                );
            }
            for (path, reason) in &cleanup.failed {
                warn!(
                    %reason,
                    path,
                    "the staging of an interrupted upload could not be removed at the boot"
                );
            }
        }
        Err(error) => {
            warn!(
                %error,
                "the staging could not be read at the boot; the interrupted uploads stay"
            );
        }
    }
    Ok((content, content_check, s3_observability))
}

/// The age past which the boot may remove an abandoned staging.
///
/// A resumable OCI session (HSP-201) outlives the process that wrote it: the
/// journal keeps the session open for `oci_upload_ttl_secs` after its last
/// chunk, and the staging is what the resume writes into. Removing a staging
/// younger than that TTL breaks a session the journal still serves, so the
/// margin is never shorter than the TTL plus a minute of slack (the journal
/// stamps the session slightly after the chunk reached the file).
fn the_staging_margin_secs(config: &AppConfig) -> u64 {
    let configured = config.content.staging_max_age_secs;
    let ttl = config.security.oci_upload_ttl_secs;
    if configured < ttl {
        warn!(
            configured,
            ttl,
            "staging_max_age_secs is shorter than the OCI upload TTL: the boot cleanup keeps \
             the staging of a session that is still resumable"
        );
    }
    configured.max(ttl.saturating_add(60))
}

/// Bootstrap the deployment whose authority is the graph (HSP-209).
///
/// This is the single profile of the service: every store is assembled by
/// [`crate::profile`] over one connected, logged-in, schema-guarded client.
/// There is no fallback: if the alpha, the CAS, or any store cannot open,
/// the boot dies with that store's own error.
///
/// What the profile does NOT carry, and says so instead of degrading:
///
/// - Nothing about the Cedar schema is missing: `SchemaStoragePort` is
///   implemented over Dgraph (`DgraphSchemaStore`), the bundle schema is
///   persisted, and the IAM schema registration runs when it is asked for.
/// - The investigation surfaces have no port over Dgraph yet: they
///   answer with their default closed behavior. (The ephemeral
///   `/repositories` registry was retired outright: no route answers
///   there any more.)
///   (The evidence reader, the risk facts and the CVE reactor are wired over
///   Dgraph: HSP-314 F3a/F3b.)
async fn bootstrap_graph_profile(
    config: &AppConfig,
    bootstrap_config: BootstrapConfig,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    info!("🕸️  Starting the Dgraph profile: the alpha is the single authority of the metadata");

    // Step 0 already ran: the security bundle, the configuration
    // validation and the storage preflight.

    // Step 1: the authority itself. Connection, ACL login and the versioned
    // schema guard (v7) inside the IAM adapter's open: no store of the
    // profile exists over a server this binary cannot speak to.
    let graph = crate::profile::GraphAuthority::connect(config).await?;

    // The Cedar schema store of the profile: one tenant of the graph, the
    // same authority as every other store. The bundle schema the deployment
    // declares is persisted under its well-known id, so the gate and the
    // persisted evaluator validate against ONE schema.
    let schema_store = Arc::new(hodei_iam::infrastructure::DgraphSchemaStore::new(
        graph.client.clone(),
        graph.tenant.as_str(),
    ));
    if let Some(schema_path) = &config.security.authorization_schema_path {
        persist_bundle_schema(schema_store.as_ref(), schema_path).await?;
    }
    let authoritative_schema_id = config
        .security
        .authorization_schema_path
        .as_ref()
        .map(|_| AUTHORIZATION_BUNDLE_SCHEMA_ID.to_string());

    // The joint per-replica budget (HSP-403): built ONCE, before the
    // content store, so the S3 write sessions and the npm/PyPI uploads
    // draw the very same pool and the very same classes. The boot says
    // what the replica enforces and what stays outside the limit, the
    // same way the capability matrix says what it does not accredit.
    let upload_budget = config.upload_budget.the_budget(config.server.max_body_size);
    match upload_budget.the_data_plane_limits() {
        Some(limits) => {
            let spool = if limits.max_spool_bytes == 0 {
                "unlimited (declared)".to_string()
            } else {
                format!("{} bytes", limits.max_spool_bytes)
            };
            let per_account = if limits.max_concurrent_per_account == 0 {
                "unlimited (declared)".to_string()
            } else {
                limits.max_concurrent_per_account.to_string()
            };
            info!(
                pool_bytes = %upload_budget.max_in_flight_bytes(),
                profile = %limits.profile_name(),
                validations = %limits.max_concurrent_validations,
                multipart_sessions = %limits.max_multipart_sessions,
                multipart_bytes = %limits.max_multipart_bytes,
                maintenance_transfers = %limits.max_maintenance_transfers,
                maintenance_bytes = %limits.max_maintenance_bytes,
                per_account = %per_account,
                spool = %spool,
                replicas = %limits.replicas,
                deployment_ceiling_bytes = %upload_budget
                    .the_deployment_ceiling()
                    .map_or(0, |ceiling| ceiling.total_bytes()),
                declared_unbudgeted_margin_bytes = %crate::upload_budget::THE_DECLARED_UNBUDGETED_MARGIN_BYTES,
                "joint data-plane budget ready: one pool per replica, every                  class bounded on top of it; the declared uncovered margin                  (SDK/TLS/framing buffers, allocator overhead, verdict                  registry, runtime stacks) stays OUTSIDE the enforced limit"
            );
        }
        None => warn!(
            "the upload budget is standalone (no joint classes): the              deployment is running without the per-replica data-plane              limits of HSP-403"
        ),
    }

    // Step 2: the bytes. The content store decision and its readiness: an S3 deployment that
    // cannot reach its bucket does not boot, and never writes the
    // filesystem CAS on the side.
    let (content, content_check, s3_observability) =
        open_content_store(config, &upload_budget).await?;

    // Step 3: the use cases over the graph. The IAM ports of the
    // composition root are the Dgraph adapter's, and the schema provider is
    // the Dgraph schema store.
    let root = crate::profile::composition_root_for_graph(
        graph.iam.clone(),
        schema_store,
        authoritative_schema_id,
    );
    let schema_version = if bootstrap_config.register_iam_schema {
        info!("📝 Registering IAM schema");
        let result = register_iam_schema(
            &*root.iam_ports.register_iam_schema,
            bootstrap_config.schema_version.clone(),
            bootstrap_config.validate_schemas,
        )
        .await?;
        info!(
            "✅ IAM schema registered successfully (version: {}, entities: {}, actions: {})",
            result.schema_version, result.entity_types_registered, result.action_types_registered
        );
        result.schema_version
    } else {
        warn!("⚠️  Skipping IAM schema registration");
        bootstrap_config
            .schema_version
            .unwrap_or_else(|| "unregistered".to_string())
    };
    let app_state = AppState::from_composition_root(schema_version.clone(), root)
        // What the deployment knows about observed conformance comes from
        // its environment: the build it runs (`HODEI_DEPLOYMENT_COMMIT`)
        // and, when it carries one, the report of the cases a run
        // observed (`HODEI_CONFORMANCE_REPORT`). A deployment that
        // declares neither says nothing about execution, and the
        // capabilities answer verifies nothing — never a verification
        // borrowed from another build.
        .with_conformance_evidence(
            crate::handlers::capabilities::ConformanceEvidence::from_environment(),
        );
    // The S3 content store's route readings, wired where the store was
    // opened: the metrics endpoint publishes them when the deployment
    // chose S3, and a filesystem deployment leaves the section closed.
    let app_state = match s3_observability {
        Some(observability) => app_state.with_s3_observability(observability),
        None => app_state,
    };

    // Step 4: the vertical stores, all over the same client, with the
    // failure of any of them stopping the boot. The joint budget travels
    // with the profile: the maintenance of the graph profile draws the
    // same classes the embedded one does, and a second S3 destination
    // shares the budget of the first client instead of doubling the
    // admission.
    let app_state =
        crate::profile::assemble_graph_profile(app_state, config, &graph, content, &upload_budget)
            .await?;

    // The tail: the body limit, the quotas (the
    // in-memory ledger; the durable
    // `DgraphQuotaStore` waits for its production consumer), and the
    // production security bundle, which on this profile is the file-based
    // gate without the persistence step.
    // The same joint budget the S3 sessions already draw (HSP-403): one
    // pool, the same classes.
    let app_state = app_state
        .with_body_limit(config.server.max_body_size)
        .with_upload_budget(upload_budget);
    // Readiness of the graph profile: the alpha (reachable + valid ACL
    // login, one authenticated read) and the content store. Without this the
    // default `NothingRequired` probe would report ready with the alpha down.
    let app_state =
        app_state.with_readiness(Arc::new(crate::readiness::CachedProbe::new(Arc::new(
            crate::readiness::ProfileProbe::new()
                .with_graph(graph.client.clone())
                .with_content(content_check),
        ))));
    let app_state = wire_quota(app_state, config, &graph).await?;
    if config.quota.max_stored_bytes_per_account.is_some()
        || config.quota.max_concurrent_uploads_per_account.is_some()
    {
        info!(
            max_stored_bytes_per_account = ?config.quota.max_stored_bytes_per_account,
            max_concurrent_uploads_per_account = ?config.quota.max_concurrent_uploads_per_account,
            durable_authority = app_state.quota.has_durable_authority(),
            "the account quotas are in force"
        );
    }
    let app_state = configure_production_security(app_state, config)?;
    // IAM administration (HSP-572): when declared, build the
    // gate-checked IAM authority over the very authorizer this
    // deployment configured, run the audited one-shot bootstrap
    // from configuration when declared (never an endpoint), and
    // hand its link resolver to the login wiring below. The
    // authority is process-local until the proprietary-store
    // adapter lands (declared at the wiring log below).
    let app_state = if config.security.iam_admin_enabled {
        let service = std::sync::Arc::new(crate::iam_admin::IamAdminService::with_in_memory_store(
            crate::iam_admin::authorization_port(app_state.authorization.clone()),
        ));
        if let (
            Some(subject),
            Some(issuer),
            Some(external_subject),
        ) = (
            config.security.iam_bootstrap_admin_subject.as_deref(),
            config.security.iam_bootstrap_admin_issuer.as_deref(),
            config.security.iam_bootstrap_admin_external_subject.as_deref(),
        ) {
            let subject_id = hodei_authz::PrincipalId::new(subject.to_string()).map_err(|error| {
                BootstrapError::Security(format!(
                    "IAM bootstrap administrator subject is invalid: {error}"
                ))
            })?;
            let hrn: hodei_authz::hodei_hrn::Hrn = subject_id.as_str().parse().map_err(|error| {
                BootstrapError::Security(format!(
                    "IAM bootstrap administrator subject must be an HRN: {error}"
                ))
            })?;
            let account = hodei_authz::AccountId::new(hrn.account().to_string()).map_err(|error| {
                BootstrapError::Security(format!(
                    "IAM bootstrap administrator account is invalid: {error}"
                ))
            })?;
            let external_id =
                hodei_authz::PrincipalId::new(external_subject.to_string()).map_err(|error| {
                    BootstrapError::Security(format!(
                        "IAM bootstrap administrator external subject is invalid: {error}"
                    ))
                })?;
            let admin_group = hodei_authz::GroupId::new("iam-admins").map_err(|error| {
                BootstrapError::Security(format!("IAM bootstrap group is invalid: {error}"))
            })?;
            service
                .bootstrap_admin(account, subject_id, issuer, external_id, admin_group)
                .map_err(|error| {
                    BootstrapError::Security(format!("IAM bootstrap administrator: {error}"))
                })?;
            info!(
                "IAM bootstrap administrator created (audited one-shot bootstrap from configuration; group iam-admins)"
            );
        }
        app_state.with_iam_admin(service)
    } else {
        app_state
    };
    // Bearer IAM authority (HSP-578): production security ran before
    // the IAM service existed (the service is gated by the authorizer
    // that step builds), so the bearer authenticator is composed with
    // the IAM link resolver here — the same service instance the
    // session wiring below re-resolves through. Without IAM
    // administration wired, [`wire_bearer_iam_authority`] leaves the
    // authenticator untouched and declares the gap.
    let app_state = wire_bearer_iam_authority(app_state, config)?;
    // Browser human login (HSP-570) with observable sessions
    // (HSP-571): when `security.authentication` is declared,
    // discovery is fetched and verified now (a mismatch or an
    // unreachable issuer fails the boot with its exact cause), the
    // crate's flow/stores/handlers are built once, and the
    // login/session routes mount through the app state. The
    // transaction and session stores are the crate's in-memory
    // ones: process-local, so this deployment serves login and
    // sessions from a single replica — declared here and in the
    // runbook, never silently multi-replica.
    let app_state = if config.security.authentication_provider.is_some() {
        let session_policy = hodei_authn::SessionPolicy::default();
        let session_store = Arc::new(hodei_authn::InMemorySessionStore::new(
            Arc::new(hodei_authn::SystemClock),
            session_policy,
        ));
        // The link authority is IAM when wired (HSP-572): the same
        // resolver instance backs login resolution and every
        // session re-validation. Without IAM administration it
        // stays the deny-all resolver and the gap is logged below.
        let resolver: Arc<dyn hodei_authn::IdentityLinkResolver> =
            match app_state.iam_admin() {
                Some(service) => Arc::new(service.link_resolver()),
                None => Arc::new(crate::login::NoLinkTableResolver),
            };
        let wiring = crate::login::wire_oidc_login_with_sessions(
            &config.security,
            resolver,
            Arc::new(crate::login::ConsoleLoginSink),
            session_policy,
            session_store,
        )
        .await
        .map_err(BootstrapError::Security)?;
        if app_state.iam_admin().is_some() {
            info!(
                idle_ttl_secs = session_policy.idle_ttl_secs,
                absolute_ttl_secs = session_policy.absolute_ttl_secs,
                "browser OIDC login declared and wired with login sessions (discovery verified at startup; /auth/login, /auth/callback, /me and POST /auth/logout mounted; login transaction and session stores are process-local/in-memory: serve from a single replica; session freshness is authoritative: every session validation re-resolves the (issuer, subject) link through the IAM authority wired by security.iam_admin_enabled and compares subject/account/groups/attributes, so a suspended identity or withdrawn membership invalidates the session on that request with no cache window). The IAM authority itself is process-local/in-memory until the proprietary-store adapter lands: links and memberships do not survive a restart, and the first administrator is re-created by the audited configuration bootstrap on each boot"
            );
        } else {
            tracing::error!(
            idle_ttl_secs = session_policy.idle_ttl_secs,
            absolute_ttl_secs = session_policy.absolute_ttl_secs,
            "browser OIDC login declared and wired with login sessions (discovery verified at startup; /auth/login, /auth/callback, /me and POST /auth/logout mounted; login transaction and session stores are process-local/in-memory: serve from a single replica; session freshness is authoritative: every session validation re-resolves the (issuer, subject) link and compares subject/account/groups/attributes, so a withdrawn link or changed evidence invalidates the session on that request with no cache window) and IAM administration is not enabled (security.iam_admin_enabled), so there is no (issuer, subject) link authority: every callback fails closed as unlinked and no session is minted. No link is invented, least of all by email. Enable IAM administration and declare the audited bootstrap administrator to serve browser login"
        );
        }
        app_state
            .with_login_routes(wiring.router)
            .with_login_sessions(wiring.sessions)
    } else {
        app_state
    };
    // The investigation limits travel without the surface: the endpoint
    // answers with its default closed behavior and no local engine is
    // opened to give it an answer.
    let app_state = app_state
        .with_investigation_limits(config.investigation.clone())
        .with_migration_import(config.migration_import.clone());
    let app_state = crate::public_url_wiring::wire_public_url_and_signing(app_state, config)?;
    // The packslip profile: the project the deployment publishes, the
    // repository where its releases live, and the identities it signs the
    // lists with. A configured key that cannot be read stops the boot: a
    // surface that cannot sign what it promises is worse than one that is
    // absent.
    let app_state = app_state.with_packslip(
        crate::packslip::Profile::from_config(&config.packslip)
            .map_err(|error| BootstrapError::Initialization(format!("packslip: {error}")))?,
    );
    let app_state = wire_graph_publishers(app_state, config, &graph).await?;
    let app_state = crate::risk_facts::wire_graph_risk_facts(app_state, config, &graph).await?;
    let app_state =
        crate::evidence_dgraph::wire_graph_evidence_reader(app_state, &graph, config).await?;
    let app_state = crate::reactor_dgraph::wire_graph_reactor(app_state, config, &graph).await?;
    let app_state =
        crate::investigation_dgraph::wire_graph_investigation(app_state, config, &graph).await?;
    if config.security.admin_api_enabled && !app_state.admin_surface_ready() {
        tracing::error!(
            "admin_api_enabled=true but no authenticator/authorizer is configured; the administrative API remains closed"
        );
    }

    info!(
        "✅ Bootstrap completed successfully on the graph profile (schema version: {})",
        schema_version
    );
    Ok(app_state)
}

/// Wires the quota of the deployment: the concurrency gate and the
/// authority of the stored bytes.
///
/// The two guarantees are wired apart. The CONCURRENCY gate is rate
/// shaping and lives in memory: it is best-effort, it forgets a restart,
/// and it says so. The STORED bytes are a promise about what the account
/// will have tomorrow, and the graph is the authority that keeps it:
/// the counters live in the same authority that holds the metadata of
/// the deployment, so they survive a restart of the process and every
/// replica of the deployment reads the same ones.
///
/// A deployment that promises a stored-bytes quota and has no authority
/// to keep that promise **does not serve**: the promise is checked
/// against the authority the deployment really has, before the first
/// request. Announcing a quota that cannot be kept is the false promise
/// this wiring exists to refuse.
async fn wire_quota(
    app_state: AppState,
    config: &AppConfig,
    graph: &crate::profile::GraphAuthority,
) -> Result<AppState, BootstrapError> {
    let limits = config.quota.the_limits();
    let authority = open_quota_authority(config, graph).await?;
    let app_state = match authority {
        Some(authority) => {
            spawn_the_quota_reconciler(Arc::clone(&authority));
            let app_state = app_state.with_quota_authority(
                limits,
                authority as Arc<dyn crate::quota::StoredBytesAuthority>,
            );
            // The CAS-aware half of the reconciliation (HSP-507): the
            // blind sweep above never touches a ticket carrying a
            // declared content, so the expired intents are answered
            // against the store on the same clock, whichever writer
            // (publication, resolution, OCI, PyPI) declared them and
            // whether or not another store ever succeeds again.
            if let Some(store) = app_state.content_store.clone() {
                spawn_the_content_intent_reconciler(store, Arc::clone(&app_state.quota));
            }
            app_state
        }
        None => app_state.with_quota(limits),
    };
    // The promise, checked against the authority the deployment really
    // has: a deployment whose wiring does not reach the authority does
    // not serve a quota it cannot keep.
    crate::quota::the_stored_bytes_promise(
        config.quota.max_stored_bytes_per_account,
        app_state.quota.has_durable_authority(),
    )
    .map_err(|refusal| BootstrapError::Initialization(format!("quota: {}", refusal.reason)))?;
    Ok(app_state)
}

/// The reconciler of the durable reservations.
///
/// Every minute it releases what the workers that died left behind: a
/// reservation whose lease died belongs to nobody, and the room of the
/// account has to come back. What already landed is not touched: those
/// bytes are stored, and un-counting them would be a lie.
fn spawn_the_quota_reconciler(authority: Arc<crate::quota_dgraph::DgraphQuotaAuthority>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            match authority.reconcile().await {
                Ok(released) if released > 0 => {
                    info!(
                        released,
                        "the quota reconciler released what the workers that died left behind"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(
                        %error,
                        "the quota reconciler could not release the reservations of the dead workers"
                    );
                }
            }
        }
    });
}

/// The reconciler of the expired publication intents (HSP-507).
///
/// Every minute it answers what the blind sweep must not touch: each
/// expired intent's declared digest is looked up in the content
/// store -- present, the intent completes its charge without any new
/// upload; absent, its reservation simply goes back, with the expiry
/// revalidated inside the release. Running on the clock, and not
/// only after some other writer's successful store, is what keeps a
/// crashed attempt's charge from depending on unrelated traffic:
/// every writer that declares an intent (publication, resolution,
/// OCI, PyPI) reconciles here, whichever one crashed.
fn spawn_the_content_intent_reconciler(
    store: Arc<dyn hodei_hub::blob::BlobStore>,
    quota: Arc<crate::quota::QuotaGate>,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            match crate::publication::reconcile_pending_content_with(
                store.as_ref(),
                quota.as_ref(),
            )
            .await
            {
                Ok(reconciled) if reconciled > 0 => {
                    info!(
                        reconciled,
                        "the content intent reconciler answered the expired publication intents"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(
                        ?error,
                        "the content intent reconciler could not answer the expired publication intents"
                    );
                }
            }
        }
    });
}

/// Opens the durable authority of the accounts' stored bytes.
///
/// The authority is the graph, and it is opened only when the deployment
/// promises a stored-bytes quota: a deployment that promises nothing
/// needs no authority, and one that promises it cannot serve without
/// one. An authority that cannot open stops the boot, for the same
/// reason: a quota that cannot be kept must not be announced.
async fn open_quota_authority(
    config: &AppConfig,
    graph: &crate::profile::GraphAuthority,
) -> Result<Option<Arc<crate::quota_dgraph::DgraphQuotaAuthority>>, BootstrapError> {
    if config.quota.max_stored_bytes_per_account.is_none() {
        return Ok(None);
    }
    let store = crate::quota_dgraph::DgraphQuotaStore::open(graph.client.clone())
        .await
        .map_err(|error| {
            BootstrapError::Initialization(format!(
                "the quota authority cannot open on the graph: {error}"
            ))
        })?;
    Ok(Some(Arc::new(
        crate::quota_dgraph::DgraphQuotaAuthority::new(
            Arc::new(store),
            graph.tenant.clone(),
            config.quota.the_limits(),
        ),
    )))
}

/// Mounts the trusted publishers (HSP-152) over the graph authority when the
/// deployment declares the credential secret.
///
/// The JWKS of the issuers goes through the egress of the proxy plane, so a
/// deployment with a secret but without the proxy plane cannot boot: the
/// exchange would have no way to obtain keys, and a feature that can only
/// fail closed is a deployment error.
async fn wire_graph_publishers(
    state: AppState,
    config: &AppConfig,
    graph: &crate::profile::GraphAuthority,
) -> Result<AppState, BootstrapError> {
    let Some(secret) = config.security.publisher_credential_secret.as_deref() else {
        return Ok(state);
    };
    let Some(plane) = state.proxy_plane.clone() else {
        return Err(BootstrapError::Security(
            "publisher_credential_secret requires the proxy plane (egress) to fetch JWKS"
                .to_string(),
        ));
    };
    let registry = crate::publishers::dgraph::DgraphPublisherRegistry::open(graph.client.clone())
        .await
        .map_err(|error| BootstrapError::Initialization(error.to_string()))?;
    let service = crate::publishers::PublishersService::new(
        Arc::new(registry),
        plane.fetcher.clone(),
        secret,
        crate::publishers::PublisherSettings::default(),
    )
    .map_err(BootstrapError::Security)?;
    info!("trusted publishers (OIDC exchange) are enabled");
    Ok(state.with_publishers(Arc::new(service)))
}

/// The store of content the deployment chose, with the operations that
/// each backend implements on its own type.
///
/// The catalog rows name a digest, and a digest has to live in exactly one
/// place: both consumers of the bytes --the probe and the garbage
/// collection-- must not decide again what the configuration already
/// decided. The shared part of the two backends is the `Arc<dyn
/// BlobStore>`; the staging cleanup travels discriminated because each
/// implementation decides what "abandoned" means with its own primitives
/// --a lock on a file, the age of the last part of a multipart upload.
enum ChosenContentStore {
    Filesystem(Arc<FileBlobStore>),
    S3(Arc<hodei_hub_s3::S3BlobStore>),
}

impl ChosenContentStore {
    /// The store every consumer --probe, scrub, GC, raw and OCI-- is
    /// given. It is the only view of the content the service ever uses.
    fn as_blob(&self) -> Arc<dyn hodei_hub::blob::BlobStore> {
        match self {
            Self::Filesystem(store) => store.clone(),
            Self::S3(store) => store.clone(),
        }
    }
}

/// Build the store of content the configuration names.
///
/// There is no fallback between backends, in either direction. The table
/// was already validated by `ContentConfig::validate`; what this adds is
/// the part that can only be done by touching the infrastructure: the
/// bucket must answer before the service says it is up, because content
/// that silently lives in two places is content the GC deletes as
/// garbage and the health probe reports as fine.
///
/// Credentials are never read from the configuration: the SDK's own
/// provider chain --environment, shared config, IAM role-- is the only
/// source, so no key can end up in a TOML file, a log line or an audit
/// record. The default chain has no timeout of its own and a deployment
/// without a bucket policy could hang the boot inside a retry loop, so
/// the check itself carries one bounded deadline; a bucket that does not
/// answer in time is an unreachable bucket, and unreachable is an error.
async fn the_content_store(
    config: &AppConfig,
    upload_budget: &crate::upload_budget::UploadBudget,
) -> Result<(ChosenContentStore, crate::readiness::ContentCheck), BootstrapError> {
    use crate::config::ContentBackend;
    match config.content.backend {
        ContentBackend::Filesystem => {
            let store = FileBlobStore::new(&config.content.cas_path).map_err(|error| {
                BootstrapError::Initialization(crate::config::redact_secrets(&format!(
                    "content directory '{}' cannot be opened: {error}. Check that it exists and the service user can write to it, or set HODEI_CONTENT__CAS_PATH.",
                    config.content.cas_path
                )))
            })?;
            // The store's readiness check: the directory
            // exists and is a directory. Nothing inside is read.
            let check = crate::readiness::ContentCheck::Filesystem {
                root: std::path::PathBuf::from(&config.content.cas_path),
            };
            Ok((ChosenContentStore::Filesystem(Arc::new(store)), check))
        }
        ContentBackend::S3 => {
            let table = config
                .content
                .s3
                .as_ref()
                // `ContentConfig::validate` refuses this combination
                // already; if we are here with no table, something
                // bypassed the validation, and the honest answer is the
                // same explicit error, not a panic.
                .ok_or_else(|| {
                    BootstrapError::Security(
                        "backend = \"s3\" requires the [content.s3] table with a bucket; \
                         there is no fallback to the filesystem"
                            .to_string(),
                    )
                })?;
            let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
            if let Some(region) = table.region.as_deref() {
                loader = loader.region(aws_config::Region::new(region.to_string()));
            }
            let sdk = loader.load().await;
            let scheme = if table.tls { "https" } else { "http" };
            let mut builder = aws_sdk_s3::config::Builder::from(&sdk)
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest());
            if let Some(endpoint) = table.endpoint.as_deref() {
                // The endpoint may be given whole --with its scheme--
                // or as a bare `host[:port]`, which is what the table
                // documents. The scheme of `tls` only prefixes what
                // does not already have one; an operator who wrote
                // https:// and tls = false said the more specific
                // thing, and that is what is obeyed.
                let url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                    endpoint.to_string()
                } else {
                    format!("{scheme}://{endpoint}")
                };
                builder = builder.endpoint_url(url);
                // The stores that are not AWS S3 --MinIO, LocalStack,
                // Ceph-- expect the bucket in the path, not in the DNS
                // name of the host. Against real AWS this is harmless
                // only for compatibility; the configuration declares the
                // endpoint precisely when it is not AWS, and an operator
                // pointing a custom endpoint expects path style.
                builder = builder.force_path_style(true);
            }
            let client = aws_sdk_s3::Client::from_conf(builder.build());
            // The capability profile is a decision of the configuration:
            // the family the endpoint belongs to names the declared
            // matrix of what the store may send and believe. Absent is
            // the conservative path (nothing unaccredited is sent), and
            // an unknown name was refused by `ContentConfig::validate`.
            let profile = table
                .profile
                .as_deref()
                .and_then(hodei_hub_s3::S3BackendProfile::from_name)
                .unwrap_or(hodei_hub_s3::S3BackendProfile::Unknown);
            // The multipart shape is a decision of the configuration
            // (HSP-403): part size and parts in flight, over the S3
            // minimum the store re-checks; absent keeps the store's own
            // defaults. The write sessions draw the joint budget's
            // multipart class: one slot per live staging stream, the
            // parts pending and the one being built under the class's
            // share.
            let mut s3_config =
                hodei_hub_s3::S3BlobConfig::new(table.bucket.clone()).with_profile(profile);
            // The endpoint version is a DECLARATION of the deployment,
            // never a probe: the store binds the capability matrix's
            // accreditations to the version it declares it runs, and a
            // version the declaration's anchor does not cover runs the
            // conservative path.
            if table.backend_version.is_some() {
                s3_config = s3_config.with_backend_version(table.backend_version.clone());
            }
            if let Some(part_size) = table.part_size {
                s3_config = s3_config.with_part_size(part_size as usize);
            }
            if let Some(parts) = table.max_inflight_parts {
                s3_config = s3_config.with_max_inflight_parts(parts as usize);
            }
            // The small-object threshold (HSP-412): content under it is
            // published with one conditional PUT and no multipart upload.
            // The store re-checks it against the part size; the
            // configuration validation already refuses anything above.
            if let Some(threshold) = table.small_object_threshold {
                s3_config = s3_config.with_small_object_threshold(threshold as usize);
            }
            if upload_budget.is_joint() {
                s3_config = s3_config.with_budget(Arc::new(
                    crate::upload_budget::MultipartBudgetAdapter::new(upload_budget.clone()),
                ));
            }
            let store = hodei_hub_s3::S3BlobStore::new(client.clone(), s3_config)
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the content store of bucket {:?} was declared with values it cannot serve: {error:?}",
                    table.bucket
                ))
            })?;
            // The preflight. `head_bucket` is the cheapest call that says
            // both "the credentials work" and "the bucket exists" -- and
            // NOTHING else: it does not say whether the backend honors a
            // conditional write, an `If-Match` delete or a range. That
            // claim lives in the declared matrix the profile selected,
            // and what it does not accredit is reported right here, at
            // boot: the store limits itself and says so, instead of
            // degrading silently (HSP-402).
            let reachable = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                client.head_bucket().bucket(table.bucket.clone()).send(),
            )
            .await;
            match reachable {
                Ok(Ok(_response)) => {
                    let capabilities = store.capabilities();
                    let limits = capabilities.the_limits();
                    // The version story, said once at boot: what the
                    // deployment declared it runs, and what the
                    // declaration's anchor makes of it. Nothing here
                    // probes the backend -- the declaration rules.
                    let anchor = capabilities.the_anchor();
                    match table.backend_version.as_deref() {
                        Some(declared) if !capabilities.the_version_covers(Some(declared)) => {
                            warn!(
                                bucket = %table.bucket,
                                profile = %profile,
                                declared_version = %declared,
                                anchor_version = %anchor.version,
                                "content store runs a declared version its declaration \
                                 does not cover: every accreditation is withdrawn and \
                                 the conservative path runs -- the declaration speaks \
                                 for its version and for no other",
                            );
                        }
                        Some(declared) => {
                            info!(
                                bucket = %table.bucket,
                                profile = %profile,
                                declared_version = %declared,
                                anchor_version = %anchor.version,
                                "content store runs the declared version its \
                                 declaration covers",
                            );
                        }
                        // No version declared: the anchor's assumption is
                        // inherited, and this is where the boot names
                        // that inheritance, so the accreditation's reach
                        // is said out loud instead of assumed.
                        None => {
                            info!(
                                bucket = %table.bucket,
                                profile = %profile,
                                anchor_version = %anchor.version,
                                "content store runs without a declared endpoint \
                                 version: the declaration's anchor is inherited \
                                 as the deployment asserts nothing -- declare \
                                 [content.s3].backend_version to have the \
                                 accreditation answer for the version actually \
                                 serving the bytes",
                            );
                        }
                    }
                    if limits.is_empty() {
                        info!(
                            bucket = %table.bucket,
                            profile = %profile,
                            "content store ready: every capability of profile \
                             '{profile}' is accredited by the declaration ({date})",
                            date = capabilities.the_declaration_date(),
                        );
                    } else {
                        let names: Vec<String> = limits
                            .iter()
                            .map(|(operation, state)| format!("{} ({state})", operation.as_str()))
                            .collect();
                        warn!(
                            bucket = %table.bucket,
                            profile = %profile,
                            limits = %names.join(", "),
                            "content store of profile '{profile}' limits itself on \
                             capabilities its declaration does not accredit \
                             ({date}): the conservative path runs and nothing \
                             unaccredited is sent or believed",
                            date = capabilities.the_declaration_date(),
                        );
                    }
                }
                // The bucket is there but not ours --403 says that more
                // often than 404, which is why both are distinguished--:
                // still an error, never a fallback.
                Ok(Err(error)) => {
                    return Err(BootstrapError::Initialization(the_bucket_failure(
                        &table.bucket,
                        &format!("cannot be used: {error:?}"),
                    )));
                }
                Err(_elapsed) => {
                    return Err(BootstrapError::Initialization(the_bucket_failure(
                        &table.bucket,
                        "did not answer within 10 seconds",
                    )));
                }
            }
            // The store's readiness check: `head_bucket`,
            // the cheapest call there is. The network budget is
            // the probe's: a bucket that does not answer produces a
            // `timeout`, not a hanging request.
            let check = crate::readiness::ContentCheck::S3 {
                client: client.clone(),
                bucket: table.bucket.clone(),
            };
            Ok((ChosenContentStore::S3(Arc::new(store)), check))
        }
    }
}

/// The startup error for a content bucket that cannot be used: what failed,
/// and what to check. Credentials never appear: the detail is redacted.
fn the_bucket_failure(bucket: &str, detail: &str) -> String {
    crate::config::redact_secrets(&format!(
        "the content bucket {bucket:?} {detail}. Check [content.s3] endpoint/region/bucket (HODEI_CONTENT__S3__ENDPOINT, HODEI_CONTENT__S3__BUCKET), that the endpoint is reachable from this host, and that the credentials of the AWS provider chain (AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY or an IAM role) may access the bucket."
    ))
}

/// Configure the production JWT authenticator and Cedar authorizer when the
/// security settings provide the complete bundle. A partial bundle is a
/// startup error, not a silent fallback to DenyAll.
fn configure_production_security(
    state: AppState,
    config: &AppConfig,
) -> Result<AppState, BootstrapError> {
    let security = &config.security;
    // Startup profile gate (hodei-authz SecurityConfig): the configured
    // execution profile must match this binary's compiled capabilities.
    // A mismatch is a boot failure, never a silent fallback to another
    // engine. The grpc capability is compiled in; its transport is not
    // wired yet (the HVP gRPC client lives with the service SDKs), so
    // the grpc profile stops here with an explicit error instead of
    // deciding locally.
    crate::effective_authorization::profile_gate(security.authorization_execution.as_deref())
        .map_err(|error| {
            BootstrapError::Security(format!("authorization profile gate: {error}"))
        })?;
    if security.authorization_execution.as_deref() == Some("grpc") {
        return Err(BootstrapError::Security(
            "grpc authorization profile selected but this binary has no HVP transport wired: refusing to fall back to local evaluation. Deploy the embedded profile until the HVP client is integrated".to_string(),
        ));
    }
    // Browser human login (HSP-570) is wired by
    // `crate::login::wire_oidc_login_with_sessions` in the async bootstrap tail
    // below: the declaration was already validated as a bundle by
    // `validate_authentication_login` during config load, and the
    // crate's provider validation runs at wiring time. Nothing here
    // falls back to bearer-only auth under a declared login provider.
    let fields = [
        security.auth_jwt_secret.is_some() || security.auth_jwks_path.is_some(),
        security.auth_issuer.is_some(),
        security.auth_audience.is_some(),
        security.authorization_policy_path.is_some(),
        security.authorization_schema_path.is_some(),
    ];
    if !fields.iter().any(|present| *present) {
        // HSP-572 corrective: IAM administration cannot ride the
        // no-bundle path. Without a bundle there is no schema to
        // declare (or check) the `Iam` actions against, so an
        // enabled surface here would mount with every administrator
        // refused forever. Refuse the boot naming the cause instead
        // of announcing an unusable capability.
        if security.iam_admin_enabled {
            return Err(BootstrapError::Security(
                "security.iam_admin_enabled is true but no production authorization bundle is declared (auth_jwt_secret or auth_jwks_path, auth_issuer, auth_audience, authorization_policy_path and authorization_schema_path are all absent): the Iam actions cannot be declared or checked without a bundle schema. Declare the complete bundle with the Iam actions in its schema, or set security.iam_admin_enabled to false"
                    .to_string(),
            ));
        }
        return Ok(state);
    }
    let (secret, jwks_path, issuer, audience, policy_path, schema_path) = (
        security.auth_jwt_secret.clone(),
        security.auth_jwks_path.clone(),
        security.auth_issuer.clone(),
        security.auth_audience.clone(),
        security.authorization_policy_path.clone(),
        security.authorization_schema_path.clone(),
    );
    let (Some(issuer), Some(audience), Some(policy_path), Some(schema_path)) =
        (issuer, audience, policy_path, schema_path)
    else {
        let missing = [
            (
                security.auth_jwt_secret.is_none() && security.auth_jwks_path.is_none(),
                "auth_jwt_secret or auth_jwks_path",
            ),
            (security.auth_issuer.is_none(), "auth_issuer"),
            (security.auth_audience.is_none(), "auth_audience"),
            (
                security.authorization_policy_path.is_none(),
                "authorization_policy_path",
            ),
            (
                security.authorization_schema_path.is_none(),
                "authorization_schema_path",
            ),
        ]
        .into_iter()
        .filter_map(|(missing, name)| missing.then_some(name))
        .collect::<Vec<_>>()
        .join(", ");
        return Err(BootstrapError::Security(format!(
            "incomplete production security bundle; missing: {missing}"
        )));
    };

    let policies = fs::read_to_string(&policy_path).map_err(|error| {
        BootstrapError::Security(format!(
            "cannot read authorization policy bundle {policy_path}: {error}"
        ))
    })?;
    let schema_text = fs::read_to_string(&schema_path).map_err(|error| {
        BootstrapError::Security(format!(
            "cannot read authorization schema {schema_path}: {error}"
        ))
    })?;
    let schema = Schema::from_json_str(&schema_text)
        .map_err(|error| BootstrapError::Security(format!("invalid Cedar schema: {error}")))?;
    // The bundle has to declare the actions the service authorizes with.
    //
    // The gate builds the Cedar uid of an action from its service and its
    // name, and the bundle has to declare exactly that action. A bundle that
    // declared the verb under another namespace would leave the gate unable
    // to decide -- Cedar refuses a request it cannot fit -- while the
    // persisted evaluator resolved the same verb against the schema and
    // reached a decision. A deployment that does not start is better than
    // one whose two circuits disagree about what an action is.
    crate::actions::check_service_declared(
        &schema,
        config.security.admin_api_enabled,
        config.security.raw_api_enabled,
        config.security.oci_api_enabled,
        config.security.investigation_api_enabled,
    )
    .map_err(|error| BootstrapError::Security(format!("invalid authorization bundle: {error}")))?;
    // An instance that mounts the trusted publishers has to be able to
    // decide who may manage them.
    if security.publisher_credential_secret.is_some() {
        crate::actions::check_publishers_declared(&schema).map_err(|error| {
            BootstrapError::Security(format!("invalid authorization bundle: {error}"))
        })?;
    }
    // An instance that serves IAM administration (HSP-572) has to
    // be able to decide every `Iam` action the service decides
    // with; a bundle without them would refuse every administrator
    // forever, so the deployment refuses to start instead.
    if config.security.iam_admin_enabled {
        crate::actions::check_iam_admin_declared(&schema).map_err(|error| {
            BootstrapError::Security(format!("invalid authorization bundle: {error}"))
        })?;
    }
    // An instance that pins passport roots has to be able to decide who may
    // verify a passport.
    if state.passport_verifier.is_some() {
        crate::actions::check_passport_declared(&schema).map_err(|error| {
            BootstrapError::Security(format!("invalid authorization bundle: {error}"))
        })?;
    }
    // An instance that can promote has to be able to decide who may.
    if state.trust_plane.is_some() {
        crate::actions::check_promotion_declared(&schema).map_err(|error| {
            BootstrapError::Security(format!("invalid authorization bundle: {error}"))
        })?;
    }

    let cedar = CedarAuthorizer::from_policies(
        &policies,
        Entities::empty(),
        Arc::new(HrnCedarMapper),
        schema,
    )
    .map_err(|error| BootstrapError::Security(format!("invalid Cedar policy bundle: {error}")))?;

    // The concrete JWT authenticator is kept whole so the same verified
    // decode that accepts a credential can also contribute its verified
    // expiration (see `CredentialExpiry`); it is then erased to the port
    // and to the expiry source over one shared instance.
    let jwt_authenticator: Arc<JwtAuthenticator> = Arc::new(build_production_jwt_authenticator(
        secret,
        jwks_path,
        issuer,
        audience,
        security.auth_jwks_allow_single_key_without_kid,
    )?);
    let authenticator: Arc<dyn hodei_authz::PrincipalAuthenticator> = jwt_authenticator.clone();
    let credential_expiry: Arc<dyn crate::auth::CredentialExpiry> = jwt_authenticator;
    // The embedded gate runs the mandatory guarantees around the Cedar
    // evaluation (authoritative local freshness; caller/binding providers
    // arrive with the IAM wiring). Failures block as Indeterminate, never
    // as a permit. Production holds no decision cache: the canonical
    // GuaranteedAuthorizer wraps the Cedar Authorizer directly (through
    // SharedAuthorizer), and retiring a permission propagates by
    // publishing a new bundle and reloading/rolling out. The cached,
    // ordered-invalidation path is the one proven in tests.
    let guaranteed = Arc::new(SharedAuthorizer::new(Arc::new(
        crate::effective_authorization::GuaranteedAuthorizer::new(Arc::new(cedar), |_| {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs() as i64)
                .unwrap_or(0);
            crate::effective_authorization::GuaranteeContext::new(
                hodei_authz::FreshnessPolicy::authoritative(),
                now_secs,
                now_secs,
            )
        }),
    )));
    Ok(state
        .with_authenticator(authenticator)
        .with_credential_expiry(credential_expiry)
        .with_authorization(guaranteed))
}

/// Build the production JWT authenticator from the declared bundle:
/// exactly one key source (HS256 secret or JWKS file). Shared by
/// [`configure_production_security`] (no IAM authority yet) and
/// [`wire_bearer_iam_authority`] (same bundle, IAM resolver composed).
fn build_production_jwt_authenticator(
    secret: Option<String>,
    jwks_path: Option<String>,
    issuer: String,
    audience: String,
    allow_single_key_fallback_without_kid: bool,
) -> Result<JwtAuthenticator, BootstrapError> {
    match (secret, jwks_path) {
        (Some(secret), None) => JwtAuthenticator::new(secret, issuer, audience)
            .map_err(|error| BootstrapError::Security(error.to_string())),
        (None, Some(jwks_path)) => {
            let text = fs::read_to_string(&jwks_path).map_err(|error| {
                BootstrapError::Security(format!("cannot read JWKS {jwks_path}: {error}"))
            })?;
            let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_str(&text)
                .map_err(|error| BootstrapError::Security(format!("invalid JWKS: {error}")))?;
            let jwks_policy = crate::auth::JwksPolicy {
                allow_single_key_fallback_without_kid,
            };
            Ok(JwtAuthenticator::from_jwks_with_policy(
                jwks,
                issuer,
                audience,
                jwks_policy,
            ))
        }
        _ => Err(BootstrapError::Security(
            "exactly one of auth_jwt_secret or auth_jwks_path is required".to_string(),
        )),
    }
}

/// Compose the IAM link authority into the bearer JWT authenticator
/// (HSP-578, PROP-I-07).
///
/// Production security runs before the IAM service exists (the service
/// is gated by the authorizer that step builds), so when IAM
/// administration is wired this rebuilds the authenticator from the
/// same declared bundle with the service's link resolver composed —
/// the same resolver instance the login/session wiring re-resolves
/// through, under the same authoritative freshness commitment: every
/// bearer authentication re-resolves its `(issuer, subject)` link, so
/// a suspended identity or withdrawn membership refuses on that
/// request with no cache window, and groups come from IAM only.
/// Rebuilding re-reads a declared JWKS file once at startup; the
/// concrete instance is swapped whole, so authenticator and verified
/// expiry source stay the same verified decode.
///
/// Without IAM administration wired the authenticator is left
/// untouched — HRN claims, no groups, nothing invented — and the gap
/// is declared at warning level when a bearer bundle is present.
fn wire_bearer_iam_authority(
    state: AppState,
    config: &AppConfig,
) -> Result<AppState, BootstrapError> {
    let security = &config.security;
    let Some(service) = state.iam_admin() else {
        if security.auth_jwt_secret.is_some() || security.auth_jwks_path.is_some() {
            tracing::warn!(
                "bearer JWT authentication has no IAM authority wired (security.iam_admin_enabled is not declared): bearer principals carry no IAM groups and link/suspension state is not consulted, so group-gated permissions cannot be exercised with bearer alone. This is the declared fail-closed posture, not a silent degradation; enable IAM administration to resolve bearer principals through the same authority as sessions"
            );
        }
        return Ok(state);
    };
    let (Some(issuer), Some(audience)) =
        (security.auth_issuer.clone(), security.auth_audience.clone())
    else {
        return Err(BootstrapError::Security(
            "security.iam_admin_enabled is true but the bearer bundle is incomplete (auth_issuer/auth_audience missing): the bearer authenticator cannot be composed with the IAM authority without its declared issuer and audience"
                .to_string(),
        ));
    };
    let resolver: Arc<dyn hodei_authn::IdentityLinkResolver> = Arc::new(service.link_resolver());
    let jwt_authenticator: Arc<JwtAuthenticator> = Arc::new(
        build_production_jwt_authenticator(
            security.auth_jwt_secret.clone(),
            security.auth_jwks_path.clone(),
            issuer,
            audience,
            security.auth_jwks_allow_single_key_without_kid,
        )?
        .with_link_resolver(resolver),
    );
    let authenticator: Arc<dyn hodei_authz::PrincipalAuthenticator> = jwt_authenticator.clone();
    let credential_expiry: Arc<dyn crate::auth::CredentialExpiry> = jwt_authenticator;
    info!(
        "bearer JWT authentication resolved through the IAM authority wired by security.iam_admin_enabled (same link resolver instance as login/session re-validation; freshness is authoritative: every bearer authentication re-resolves the (issuer, subject) link, so a suspended identity or withdrawn membership is refused on that request with no cache window, and groups/attributes come from IAM memberships only, never from token claims)"
    );
    Ok(state
        .with_authenticator(authenticator)
        .with_credential_expiry(credential_expiry))
}

/// Id under which a schema stored without an explicit version is kept.
///
/// It is both the record id and the version the record declares, so the
/// reader can always find it again.
pub const UNVERSIONED_SCHEMA_ID: &str = "latest";

/// Persist the Cedar schema the deployment's authorization bundle declares,
/// in the envelope the build-schema use case writes, under the id that
/// makes it the authoritative one.
async fn persist_bundle_schema(
    storage: &dyn SchemaStoragePort,
    schema_path: &str,
) -> Result<(), BootstrapError> {
    let raw = fs::read_to_string(schema_path).map_err(|error| {
        BootstrapError::Security(format!(
            "cannot read authorization schema {schema_path}: {error}"
        ))
    })?;
    let fragment: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|error| BootstrapError::Security(format!("invalid Cedar schema: {error}")))?;
    let envelope = serde_json::json!({
        "format": "cedar-schema-fragments-v1",
        "fragments": [fragment],
    });
    storage
        .save_schema(
            envelope.to_string(),
            Some(AUTHORIZATION_BUNDLE_SCHEMA_ID.to_string()),
        )
        .await
        .map_err(|error| BootstrapError::Security(format!("cannot persist schema: {error}")))?;
    Ok(())
}

/// Register the IAM schema using the provided use case
async fn register_iam_schema(
    use_case: &dyn hodei_iam::features::register_iam_schema::ports::RegisterIamSchemaPort,
    version: Option<String>,
    validate: bool,
) -> Result<RegisterIamSchemaResult, Box<dyn std::error::Error + Send + Sync>> {
    let mut command = RegisterIamSchemaCommand::new().with_validation(validate);

    if let Some(v) = version {
        command = command.with_version(v);
    }

    let result = use_case
        .register(command)
        .await
        .map_err(|e| BootstrapError::SchemaRegistration(e.to_string()))?;

    Ok(result)
}

#[cfg(test)]
mod staging_margin_tests {
    use super::*;

    /// The cleanup margin never undercuts the life of a resumable session.
    #[test]
    fn the_staging_margin_never_undercuts_the_upload_ttl() {
        let mut config = AppConfig::default();
        config.content.staging_max_age_secs = 3600;
        config.security.oci_upload_ttl_secs = 86_400;
        assert_eq!(the_staging_margin_secs(&config), 86_460);
        config.security.oci_upload_ttl_secs = 600;
        assert_eq!(the_staging_margin_secs(&config), 3600);
    }
}

#[cfg(test)]
mod iam_admin_bundle_tests {
    use super::*;
    use crate::composition_root::CompositionRoot;
    use async_trait::async_trait;
    use hodei_policies::build_schema::error::BuildSchemaError;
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
    impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort
        for StubPolicyAdapter
    {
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

    fn bare_state() -> AppState {
        let root =
            CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
        AppState::from_composition_root("test".to_string(), root)
    }

    /// HSP-572 corrective: IAM administration enabled with no
    /// production bundle at all must refuse the boot (there is no
    /// schema to declare the `Iam` actions against) instead of
    /// riding the no-bundle early return.
    #[test]
    fn iam_admin_enabled_without_any_bundle_is_refused() {
        let mut config = AppConfig::default();
        config.security.iam_admin_enabled = true;
        match configure_production_security(bare_state(), &config) {
            Ok(_) => panic!("enabled IAM without a bundle must refuse to boot"),
            Err(error) => assert!(
                format!("{error}").contains("iam_admin_enabled"),
                "{error}"
            ),
        }
        // Without the enablement the no-bundle path stays open.
        let mut config = AppConfig::default();
        config.security.iam_admin_enabled = false;
        match configure_production_security(bare_state(), &config) {
            Ok(_) => {}
            Err(error) => panic!("no bundle and no IAM administration stays valid: {error}"),
        }
    }
}
