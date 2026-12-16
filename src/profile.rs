//! The boot profile over the single authority of the graph (HSP-209).
//!
//! This module is the seam that was missing between the pieces already built:
//! each vertical store of the graph (`DgraphCatalogStore`, `DgraphIamAdapter`,
//! `DgraphTrustStore`, `DgraphDecisionStore`, `DgraphProvenanceLedger`,
//! `DgraphJournal`) exists and is tested in isolation against a real alpha.
//! Here **all of them are assembled against the same connected client**, in
//! the order the dependencies impose, and the production deployment's
//! `AppState` is obtained: Dgraph for metadata, S3 for bytes, Cedar
//! for decisions. There is no second metadata store anywhere:
//! the graph is the only profile (configuration validation requires
//! `[graph]`, [`crate::config::AppConfig::validate`]) -- if the profile cannot be
//! assembled, boot dies with the error of the specific piece instead of
//! degrading.
//!
//! The composition is intentionally **fail-before-degrade**: the versioned-schema
//! guard (`ensure_ready`, v7) is the first gate
//! and is run by the IAM adapter --no store exists over a server the
//! binary does not understand--, and each later open propagates its typed
//! error. An unreachable alpha, an incompatible schema or a bucket
//! declared unreachable produce the same result: the service does not
//! start.
//!
//! Surfaces deliberately **not wired** in this profile (blockers
//! recorded in `target/uat/hsp209/evidencia.md`, not degradations):
//!
//! - Cedar schema persistence: implemented by `DgraphSchemaStore`
//!   (HSP-314 P2), a tenant of the same graph. The bundle schema and the
//!   IAM registry schema survive restarts and policies are validated
//!   against it.
//! - `/repositories` registry (`RepositoryReader/Writer` surface):
//!   no implementation over Dgraph (in-memory registry). The
//!   catalog repository (`/catalog/repositories`) is wired,
//!   and it is the one the vertical modalities use.
//! - Evidence, capsules and investigation over the graph: the stores
//!   exist (`hodei-evidence-storage`, `src/bundles/capsule_dgraph.rs`)
//!   but the service's read wrappers are generic over the embedded
//!   engine or have no handler adapter; the profile answers with the
//!   default behavior (honest 503/404).
//! - Durable quotas: `DgraphQuotaStore` is the authority of
//!   the stored bytes of every account, and the profile wires it: the
//!   counters live in the same authority that holds the metadata of the
//!   deployment, so they survive a restart and every replica reads the
//!   same ones. The concurrency gate stays in memory -- it is rate
//!   shaping, and it says so.

use std::sync::Arc;

use hodei_catalog::AllowAllAuthorizer;
use hodei_graph_client::{GraphClient, Tenant};
use hodei_iam::infrastructure::DgraphSchemaStore;
use hodei_iam::infrastructure::dgraph::DgraphIamAdapter;
use hodei_trust_policy_storage::{DgraphDecisionStore, DgraphTrustStore};

use crate::app_state::AppState;
use crate::audit::TracingAuditSink;
use crate::blob_probe::BlobStoreProbe;
use crate::bootstrap::BootstrapError;
use crate::composition_root::CompositionRoot;
use crate::config::AppConfig;
use crate::oci::session_journal::DgraphJournal;
use crate::proxy::dgraph_ledger::DgraphProvenanceLedger;
use crate::trust::cache::CachedTrustLedger;

/// The profile's graph: a single connected, authenticated client, with the
/// versioned-schema guard already passed, shared by all the
/// stores. Two clients would be two sessions against the same alpha; the
/// profile talks to one.
pub struct GraphAuthority {
    /// The shared connected client every store of the profile is opened on.
    pub client: Arc<GraphClient>,
    /// The tenant name the durable writers of this profile key under.
    pub tenant: Tenant,
    /// The IAM adapter: the six policy ports of the composition root.
    pub iam: Arc<DgraphIamAdapter>,
}

impl GraphAuthority {
    /// Opens the profile's authority: real connection (TLS with the declared CA and
    /// server name), ACL login with the declared credentials,
    /// and --inside the IAM adapter's open-- the v7 schema guard. Each
    /// step is a gate: none degrades to the next one or to the embedded
    /// engine.
    pub async fn connect(config: &AppConfig) -> Result<Self, BootstrapError> {
        let graph_config = config
            .graph
            .as_ref()
            .ok_or_else(|| {
                BootstrapError::Initialization(
                    "the graph profile requires a [graph] section".to_string(),
                )
            })?
            .clone();
        let endpoint = graph_config.endpoint.clone();
        let mut client = GraphClient::connect(graph_config.clone())
            .await
            .map_err(|error| {
                BootstrapError::DatabaseConnection(format!(
                    "cannot reach the Dgraph alpha at {endpoint}: {error}"
                ))
            })?;
        client.login().await.map_err(|error| {
            BootstrapError::DatabaseConnection(format!(
                "the Dgraph alpha at {endpoint} refused the login: {error}"
            ))
        })?;
        // The schema gate lives in the adapter's open: ensure_ready
        // (v7) decides whether this binary can write to that server. An
        // alpha that is compatible but has a very old or too new schema returns
        // the typed error and boot dies there, without touching anything local.
        let iam = Arc::new(
            DgraphIamAdapter::open(Arc::new(client))
                .await
                .map_err(|error| {
                    BootstrapError::Initialization(format!(
                        "the graph at {endpoint} is not ready for this binary: {error}"
                    ))
                })?,
        );
        let client = iam.client().clone();
        // The profile's durable tenant is the login namespace: the
        // convention of whoever writes, not a second authority. (The ACL
        // namespace is numeric by design; the graph's key tenants are
        // text and here it is named by that number.)
        let namespace = graph_config.namespace.to_string();
        let tenant = Tenant::new(&namespace).map_err(|error| {
            BootstrapError::Initialization(format!(
                "the graph namespace names an invalid tenant: {error}"
            ))
        })?;
        Ok(Self {
            client,
            tenant,
            iam,
        })
    }
}

/// Assembles the production profile's `AppState` over the single authority.
///
/// The order is not decorative:
///
/// 1. `GraphAuthority::connect` -- one client, one login, the v7 guard
///    already passed (the bootstrap does it before calling here).
/// 2. The content store arrives already open from the bootstrap: the byte CAS
///    is opened before the catalog because the integrity probe that
///    the catalog receives depends on it.
/// 3. `DgraphCatalogStore::open` + `with_probe`: catalog repositories,
///    assets, versions, tags, search, content ledger and the coordinated
///    GC ledger, all over the graph.
/// 4. `DgraphTrustStore` (with the embedded profile's TTL cache on top) and
///    `DgraphDecisionStore`: the promotion plane with the decisions over
///    the same authority.
/// 5. `DgraphProvenanceLedger` + `ProxyPlane`: the remote proxy's provenance
///    ledger over the graph.
/// 6. `DgraphJournal` + `UploadRegistry::with_journal`: resumable OCI sessions
///    whose authority is the graph, not process memory.
///
/// Any failure is terminal: there is no branch that "continues without the graph".
pub async fn assemble_graph_profile(
    state: AppState,
    config: &AppConfig,
    graph: &GraphAuthority,
    content: Arc<dyn hodei_hub::blob::BlobStore>,
    budget: &crate::upload_budget::UploadBudget,
) -> Result<AppState, BootstrapError> {
    let client = graph.client.clone();
    let endpoint = config
        .graph
        .as_ref()
        .map(|g| g.endpoint.clone())
        .unwrap_or_default();

    // 3a. The trust ledger: grants live in the same authority
    //    as the catalog that mentions them. It is opened before the catalog because
    //    search reads it. On top, the same read TTL cache the embedded
    //    profile uses.
    let trust: Arc<dyn hodei_catalog::TrustLedger> = Arc::new(
        DgraphTrustStore::open(client.clone(), graph.tenant.clone())
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the trust ledger cannot open on the graph at {endpoint}: {error}"
                ))
            })?,
    );
    // The cache checks the shared authority's invalidation watermark (HSP-320)
    // so that a revocation by another node is honored within the lease.
    let trust_ledger: Arc<dyn hodei_catalog::TrustLedger> = Arc::new(
        CachedTrustLedger::with_capacity(
            trust,
            crate::trust::cache::DEFAULT_TTL,
            config.trust.cache_max_entries,
        )
        .with_verify(std::time::Duration::from_secs(
            config.trust.revocation_verify_secs,
        )),
    );

    // 2b. The store the reads go through. With a migration destination the reads
    //    follow the location journal (HSP-325); the journal lives in the catalog
    //    that is opened next, so it is plugged in afterwards. A digest without a
    //    row is read from the content store exactly as before. The destination
    //    must exist (a typo never creates a store). HSP-418: the destination may
    //    also be declared BY REFERENCE -- a directory or another S3-compatible
    //    store, named in the configuration; the two keys are mutually exclusive
    //    and `ContentConfig::validate` refuses the ambiguity.
    //
    //    The destination is also reduced to its stable identity (the
    //    normalized, secret-free reference of the PLACE): the gate that runs
    //    once the journal is plugged proves that the placed rows of the
    //    journal belong to this very place, and refuses the boot when they do
    //    not -- a relocated configuration must never reinterpret them.
    let relocation = match (
        &config.content.migration_destination,
        config.content.migration_destination_path.as_deref(),
    ) {
        (Some(destination), _) => {
            let identity = destination.the_stable_identity();
            let destination: Arc<dyn hodei_hub::BlobStore> = match destination {
                crate::config::MigrationDestination::Filesystem { path } => {
                    let directory = std::path::Path::new(path);
                    if !directory.is_dir() {
                        return Err(BootstrapError::Initialization(format!(
                            "content.migration_destination '{path}' is not an existing directory: \
                             the migration destination is never created by the service"
                        )));
                    }
                    Arc::new(
                        hodei_hub::blob::FileBlobStore::new(directory).map_err(|error| {
                            BootstrapError::Initialization(format!(
                                "the migration destination '{path}' cannot be opened: {error}"
                            ))
                        })?,
                    )
                }
                crate::config::MigrationDestination::S3(table) => {
                    the_s3_destination(table, budget).await?
                }
            };
            let journal = Arc::new(crate::recovery::located::DeferredJournal::default());
            let served: Arc<dyn hodei_hub::BlobStore> = Arc::new(
                crate::recovery::LocatedStore::new(
                    content.clone(),
                    destination.clone(),
                    journal.clone(),
                )
                .with_read_ceiling(config.content.located_read_max_bytes)
                .map_err(|error| BootstrapError::Initialization(error.to_owned()))?,
            );
            Some((destination, journal, served, identity))
        }
        (None, Some(path)) => {
            let directory = std::path::Path::new(path);
            if !directory.is_dir() {
                return Err(BootstrapError::Initialization(format!(
                    "content.migration_destination_path '{path}' is not an existing directory: \
                     the migration destination is never created by the service"
                )));
            }
            let destination = hodei_hub::blob::FileBlobStore::new(directory).map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the migration destination '{path}' cannot be opened: {error}"
                ))
            })?;
            let destination: Arc<dyn hodei_hub::BlobStore> = Arc::new(destination);
            let identity = crate::config::the_stable_identity_of_path(path);
            let journal = Arc::new(crate::recovery::located::DeferredJournal::default());
            let served: Arc<dyn hodei_hub::BlobStore> = Arc::new(
                crate::recovery::LocatedStore::new(
                    content.clone(),
                    destination.clone(),
                    journal.clone(),
                )
                .with_read_ceiling(config.content.located_read_max_bytes)
                .map_err(|error| BootstrapError::Initialization(error.to_owned()))?,
            );
            Some((destination, journal, served, identity))
        }
        (None, None) => None,
    };
    let served: Arc<dyn hodei_hub::BlobStore> = relocation
        .as_ref()
        .map_or_else(|| content.clone(), |(_, _, served, _)| served.clone());

    // 2c. The local hot cache of verified content (HSP-416, LST-13):
    //     OPT-IN, off by default. When it is on, the SERVING store
    //     becomes a cache decorator of the authority above — behind the
    //     verified reader, which stays exactly as it is, and behind the
    //     authorization/trust verdicts of the request, which are taken
    //     per request before any store is touched. The GC and the scrub
    //     keep the RAW store: they audit and reclaim the durable CAS,
    //     and the collector never sees the cache.
    let served: Arc<dyn hodei_hub::BlobStore> = if config.content.hot_cache.enabled {
        let shape = config
            .content
            .hot_cache
            .the_shape_of(&config.content.cas_path);
        let cache = hodei_hub::hot_cache::HotBlobCache::open(Arc::clone(&served), shape).map_err(
            |error| {
                BootstrapError::Initialization(format!(
                    "the hot cache of verified content cannot be opened: {error}"
                ))
            },
        )?;
        tracing::info!(
            entries = cache.the_entries().0,
            reserved_bytes = cache.the_entries().1,
            "the hot cache of verified content is ON (opt-in): the serving reads pay the authority only on a miss"
        );
        Arc::new(cache)
    } else {
        served
    };

    // 3. The catalog over the graph. The authorizer is the pass-through one:
    //    real policy decisions happen at the application boundary with Cedar
    //    (`crate::resolution::authorize_repository` for reads and
    //    `crate::publication::authorize_write` -> `AuthorizedWrite` for writes);
    //    the integrity probe comes from the CAS opened earlier.
    let catalog = Arc::new(
        hodei_catalog_storage::DgraphCatalogStore::open(
            client.clone(),
            Arc::new(AllowAllAuthorizer),
        )
        .await
        .map_err(|error| {
            BootstrapError::Initialization(format!(
                "the catalog cannot open on the graph at {endpoint}: {error}"
            ))
        })?
        // The integrity probe watches the SERVING store, not the raw one
        // (HSP-325): with a relocation switched, the origin deliberately
        // does NOT hold the blob any more -- the location journal decides
        // where the content lives, and a probe on the raw origin would
        // answer "missing" for exactly the content the reads still serve,
        // refusing downloads the surface must answer. The hot cache
        // (HSP-416) rides on this same view: inside the lease its length
        // answers from the admitted entry -- the declared bound every
        // serving read carries -- and past the lease it revalidates with
        // the source before answering, so a deletion is learned exactly
        // when any other serving read would learn it. The DURABILITY
        // audits stay on the raw store: the GC and the scrub below keep
        // `content`, and they are the ones that may declare what the
        // durable CAS holds.
        .with_probe(Arc::new(BlobStoreProbe::new(served.clone())))
        // The search serves the trusted channel and the trust state of every
        // result from the same ledger the download path reads.
        .with_trust_ledger(trust_ledger.clone()),
    );
    if let Some((_, journal, _, identity)) = &relocation {
        journal.plug(catalog.clone());
        // The gate: the placed rows of the journal belong to one destination,
        // and a boot may only serve them with the destination they were
        // written for. A configuration that names another place (or a state
        // that predates the record) cannot prove where its rows point, so the
        // boot refuses and NOTHING is served or moved: the origin stays
        // exactly as it is, and so does every phase of the journal.
        if let Err(refusal) =
            crate::recovery::located::the_placement_gate(journal.as_ref(), identity).await
        {
            return Err(BootstrapError::Initialization(refusal.to_string()));
        }
    }
    let reader: Arc<dyn hodei_catalog::CatalogReader> = catalog.clone();
    let writer: Arc<dyn hodei_catalog::CatalogWriter> = catalog.clone();
    let searcher: Arc<dyn hodei_catalog::CatalogSearch> = catalog.clone();
    let ledger: Arc<dyn hodei_catalog::ContentLedger> = catalog.clone();

    // The pieces of the promotion plane: the decision ledger over the
    // graph and the policy the deployment declares. As in the
    // embedded one: a declared but unreadable policy stops boot; an
    // undeclared one leaves every promotion rejected with a recorded decision.
    let policies = crate::trust::promotion::registry_from(
        config.trust.policy_file.as_deref(),
        &config.trust.policy_id,
    )
    .map_err(BootstrapError::Initialization)?;
    let decisions = Arc::new(
        DgraphDecisionStore::open(client.clone())
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the trust decisions cannot open on the graph at {endpoint}: {error}"
                ))
            })?,
    );
    // The Policy Studio's lifecycle over the same graph: per-account
    // revisions, head (CAS) and events. The separation of editor and
    // approver is required: whoever saves a revision cannot activate it.
    let lifecycle: Arc<dyn hodei_trust_policy::LifecycleStore> = Arc::new(
        hodei_trust_policy_storage::DgraphLifecycleStore::open(
            client.clone(),
            hodei_trust_policy::lifecycle::SeparationPolicy::required(),
        )
        .await
        .map_err(|error| {
            BootstrapError::Initialization(format!(
                "the policy lifecycle cannot open on the graph at {endpoint}: {error}"
            ))
        })?,
    );

    // The plane decides with the head each account activated in the Policy
    // Studio, read on every decision (HSP-321). An account with no head has
    // no policy (fail closed). The deployment's trust policy file, when
    // declared, is an explicit seed that answers only for accounts that never
    // activated anything; it is never consulted for an account with a head.
    let plane = Arc::new(crate::trust::promotion::TrustPlane::per_account(
        decisions,
        lifecycle.clone(),
        policies,
        config.trust.policy_id.clone(),
        chrono::Duration::seconds(i64::from(
            u32::try_from(config.trust.grant_max_validity_secs.max(1)).unwrap_or(u32::MAX),
        )),
    ));

    // 5. The remote proxy's provenance: the durable ledger over the graph.
    let provenance_ledger: Arc<dyn hodei_catalog::ProvenanceLedger> = Arc::new(
        DgraphProvenanceLedger::open(client.clone())
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the provenance ledger cannot open on the graph at {endpoint}: {error}"
                ))
            })?,
    );
    // The proxy plane: the same wiring as the embedded profile, with the
    // graph's ledger.
    let egress = crate::proxy::egress::EgressPolicy::new(config.proxy.allowed_hosts.clone())
        .map_err(|error| BootstrapError::Initialization(error.to_string()))?;
    for name in &config.proxy.allowed_credentials {
        hodei_catalog::CredentialRef::parse(&format!("env:{name}"))
            .map_err(|error| BootstrapError::Initialization(error.to_string()))?;
    }
    let fetcher = crate::proxy::fetch::ProxyFetcher::new(
        egress,
        crate::proxy::fetch::FetchLimits {
            connect_timeout: std::time::Duration::from_secs(config.proxy.connect_timeout_secs),
            total_timeout: std::time::Duration::from_secs(config.proxy.total_timeout_secs),
            max_bytes: config.proxy.max_bytes,
        },
        config.proxy.max_concurrent,
    )
    .with_allowed_credentials(config.proxy.allowed_credentials.iter().cloned())
    .with_offline(config.proxy.offline);
    // The mirror of the upstream MCP registry (HSP-380): it reads the
    // **configured** upstream with the **same** egress client, and
    // therefore with the same egress policy. A deployment that does not
    // declare a mirror does not mirror, and the surface says so.
    let mirror_plane = match config.mcp.mirror.as_ref() {
        Some(mirror) => {
            let upstream = mirror.upstream.to_upstream().map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the upstream of the mirror is not valid: {error}"
                ))
            })?;
            Some(Arc::new(crate::mirror::MirrorPlane::new(
                upstream,
                std::time::Duration::from_secs(mirror.ttl_secs),
                mirror.max_pages,
                mirror.page_limit,
                fetcher.clone(),
            )))
        }
        None => None,
    };
    let proxy_plane = Arc::new(crate::proxy::ProxyPlane::new(fetcher, provenance_ledger));
    // The rollback/freeze ledger of signed mirror indexes (HSP-167): durable
    // on the same graph, so the accepted dates survive a restart.
    let mirror_metadata: Arc<dyn crate::proxy::metadata_guard::MirrorMetadataLedger> = Arc::new(
        crate::proxy::dgraph_metadata_ledger::DgraphMirrorMetadataLedger::open(client.clone())
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the mirror metadata ledger cannot open on the graph at {endpoint}: {error}"
                ))
            })?,
    );

    // GC and scrub: they read the roots of the same graph catalog and reclaim
    // from the same CAS; it is the only thing that deletes bytes.
    let scrub = crate::recovery::Scrubber::new(
        ledger.clone(),
        content.clone(),
        std::time::Duration::from_secs(config.content.gc_grace_secs),
    )
    .map(|scrubber| scrubber.with_maintenance_budget(budget.clone()));
    let gc = crate::gc::GcService::new(
        ledger.clone(),
        content.clone(),
        std::time::Duration::from_secs(config.content.gc_grace_secs),
    );

    // 6. Resumable OCI sessions: the durable journal over the graph
    //    instead of the in-memory registry.
    let journal = Arc::new(
        DgraphJournal::open(client.clone(), graph.tenant.as_str())
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the OCI session journal cannot open on the graph at {endpoint}: {error}"
                ))
            })?,
    );
    let uploads = crate::oci::uploads::UploadRegistry::with_journal(
        std::time::Duration::from_secs(config.security.oci_upload_ttl_secs),
        config.security.oci_max_concurrent_uploads,
        journal,
    );

    // The profile's audit delivery machine: the durable outbox over the
    // graph has a consumer at last. The dispatcher is started here, in
    // the composition, with its lease, its page budget and its owner, and
    // it runs for the replica's lifetime: every pass claims the waiting
    // events, delivers them to the sink and marks only what the sink said
    // so, so the history the catalog wrote transactionally survives
    // restarts and lost marks without duplicating the delivery.
    //
    // The HTTP surface's sink stays the diagnostic one (tracing): the
    // events with a REQUIRED trail are the ones the catalog writes inside
    // its own transaction, and the ones this worker carries; the generic
    // HTTP audit is declared best-effort at its seam (`crate::handlers`).
    let outbox = Arc::new(hodei_catalog_storage::DgraphAuditOutbox::new(Arc::clone(
        &client,
    )));
    // The same handle the worker drains is the one the audit history
    // reads: one store, so what the history says and what the delivery
    // does cannot disagree about which events there are.
    let audit_outbox_handle = outbox.clone();
    let dispatcher = hodei_audit::AuditDispatcher::new(
        outbox.clone(),
        Arc::new(hodei_audit::TracingAuditSink),
    )
    .with_lease(std::time::Duration::from_secs(AUDIT_DELIVERY_LEASE_SECS))
    .with_budget(AUDIT_DELIVERY_PAGE_BUDGET);
    AuditDelivery::start(
        dispatcher,
        outbox,
        std::time::Duration::from_secs(AUDIT_DELIVERY_CADENCE_SECS),
    );

    // The verified spool: the private, EPHEMERAL place
    // the strict read above 1 MiB stages in, declared by the deployment
    // and decoupled from the durable CAS — never derived from it, never
    // falling back to it. The preflight is loud on purpose: an unwritable
    // spool place is every download above 1 MiB failing after a boot that
    // looked healthy, so the boot refuses instead, and whatever the last
    // life of this replica left in the spool is reclaimed (own files
    // only, anything else is never touched).
    let reclaimed_leftovers = config
        .content
        .preflight_verified_spool()
        .map_err(|error| BootstrapError::Initialization(error.to_string()))?;
    tracing::info!(
        spool = %config.content.the_verified_spool_dir().display(),
        reclaimed_leftovers,
        "verified spool ready: a private writable place with its own declared ceiling, \
         decoupled from the durable CAS"
    );

    // The authority of the per-fragment evidence: the GRAPH is the
    // anchor of the manifests, and the byte store is not. It is wired
    // only when the deployment opted in: without the opt-in there is no
    // registration, every read keeps the strict route, and the graph
    // carries no evidence at all.
    let manifest_authority: Option<Arc<dyn hodei_hub::integrity_manifest::ManifestAuthority>> =
        if config.content.manifest.enabled {
            let authority = crate::integrity_registry::DgraphManifestAuthority::open(
                client.clone(),
            )
            .await
            .map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the authority of the per-fragment evidence cannot open on the graph at \
                         {endpoint}: {error}"
                ))
            })?;
            Some(Arc::new(authority))
        } else {
            None
        };

    let state = state
        .with_audit_outbox(audit_outbox_handle)
        .with_catalog(reader, writer)
        .with_catalog_search(searcher)
        .with_apt_snapshot_store(catalog.clone())
        .with_rpm_snapshot_store(catalog.clone())
        .with_trust_ledger(trust_ledger)
        .with_proxy_plane(proxy_plane)
        .with_mirror_metadata(mirror_metadata)
        .with_trust_plane(plane)
        .with_policy_studio(lifecycle, config.trust.policy_id.clone())
        .with_content_store(served.clone())
        .with_verified_spool_dir(config.content.the_verified_spool_dir())
        .with_manifest_route(crate::manifest_route::ManifestRoute::of(
            &config.content.manifest,
        ))
        .with_uploads(Arc::new(uploads));
    // The authority of the per-fragment evidence, when the deployment
    // opted in: without it the reads keep the strict route, and the
    // content keeps its spool.
    let state = match manifest_authority {
        Some(authority) => state.with_manifest_authority(authority),
        None => state,
    };
    // GC and scrub open or warn, as in the embedded profile: a
    // deletion surface that cannot check what is alive is a
    // surface that must remain closed, not one that deletes blindly.
    let state = match mirror_plane {
        Some(plane) => state.with_mirror(plane),
        None => state,
    };
    let state = match scrub {
        Ok(scrub) => state.with_scrub(Arc::new(scrub)),
        Err(error) => {
            tracing::warn!(%error, "the integrity scrub is not available");
            state
        }
    };
    // Self-healing opens only when the deployment names a repair source: the
    // bytes never come from anywhere the operator did not choose.
    let state = match config.content.repair_source_path.as_deref() {
        Some(path) => {
            let directory = std::path::Path::new(path);
            if !directory.is_dir() {
                return Err(BootstrapError::Initialization(format!(
                    "content.repair_source_path '{path}' is not an existing directory: \
                     the repair source is never created by the service"
                )));
            }
            let source = hodei_hub::blob::FileBlobStore::new(directory).map_err(|error| {
                BootstrapError::Initialization(format!(
                    "the repair source '{path}' cannot be opened: {error}"
                ))
            })?;
            state.with_repairer(Arc::new(
                crate::recovery::Repairer::new(
                    content.clone(),
                    Arc::new(source),
                    config.content.repair_max_bytes,
                )
                // The repair draws the joint budget's maintenance class:
                // its turns and its share, never the whole pool.
                .with_maintenance_budget(budget.clone()),
            ))
        }
        None => state,
    };
    // Migration and relocation open only when the deployment names a
    // destination: where the copies go is never decided by a request.
    let state = match relocation {
        Some((destination, journal, _, _)) => state
            .with_migrator(Arc::new(
                crate::recovery::Migrator::new(
                    content.clone(),
                    destination.clone(),
                    config.content.migration_max_blob_bytes,
                    config.content.migration_max_request_bytes,
                )
                // The same maintenance class: migration and repair spend
                // the same turns of the same replica.
                .with_maintenance_budget(budget.clone()),
            ))
            .with_relocator(Arc::new(
                crate::recovery::Relocator::new(
                    content.clone(),
                    destination,
                    journal,
                    ledger.clone(),
                    config.content.migration_max_blob_bytes,
                )
                .with_maintenance_budget(budget.clone()),
            )),
        None => state,
    };
    // The roots of the passport verification are the operator's file or
    // nothing: a declared file that cannot be used stops the boot.
    let state = match config.trust.passport_verification_file.as_deref() {
        Some(path) => state.with_passport_verifier(Arc::new(
            crate::passport_verify::PassportVerifier::from_file(path)
                .map_err(|error| BootstrapError::Initialization(error.to_string()))?,
        )),
        None => state,
    };
    let state = match gc {
        Ok(gc) => state.with_gc(Arc::new(gc)),
        Err(error) => {
            tracing::warn!(%error, "the garbage collection is not available");
            state
        }
    };
    // The tiering advisor opens only with a validated ladder: without one the
    // endpoint answers closed (HSP-326).
    let state = match config.tiering.clone() {
        Some(tiering) => state.with_tiering(Arc::new(
            crate::tiering::TieringAdvisor::new(tiering).map_err(BootstrapError::Initialization)?,
        )),
        None => state,
    };
    let state = state.with_audit_sink(Arc::new(TracingAuditSink));

    tracing::info!(
        endpoint = %endpoint,
        tenant = %graph.tenant.as_str(),
        "the graph profile assembled: catalog, trust, decisions, provenance, journal, GC and the CAS of bytes"
    );
    Ok(state)
}

/// The second destination of a migration, BY REFERENCE (HSP-418): an
/// S3-compatible store built from the same declaration the origin uses, with
/// the credential chain the deployment chose -- no key ever travels through
/// the configuration. The store validates its own declaration; the bucket's
/// reachability is proven by the first migration that uses it (a destination
/// that does not answer fails that migration closed, and never touches the
/// origin), which is why the boot does not head_bucket it: a destination down
/// at boot must not keep a healthy origin from serving.
///
/// The budget travels to the destination as the origin's does: when the
/// deployment runs the joint budget, the destination's write sessions draw
/// the SAME joint pool the origin's sessions draw, so the two clients of a
/// migration share one admission instead of doubling the traffic. The
/// sharing is of the budget only: the client keeps its own credential chain
/// from this very declaration, and no credential changes hands.
async fn the_s3_destination(
    table: &crate::config::S3ContentConfig,
    budget: &crate::upload_budget::UploadBudget,
) -> Result<Arc<dyn hodei_hub::BlobStore>, BootstrapError> {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(region) = table.region.as_deref() {
        loader = loader.region(aws_config::Region::new(region.to_string()));
    }
    let sdk = loader.load().await;
    let scheme = if table.tls { "https" } else { "http" };
    let mut builder = aws_sdk_s3::config::Builder::from(&sdk)
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest());
    if let Some(endpoint) = table.endpoint.as_deref() {
        let url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
            endpoint.to_string()
        } else {
            format!("{scheme}://{endpoint}")
        };
        builder = builder.endpoint_url(url).force_path_style(true);
    }
    let client = aws_sdk_s3::Client::from_conf(builder.build());
    let s3_config = the_destination_s3_config(table, Some(budget));
    let store = hodei_hub_s3::S3BlobStore::new(client, s3_config).map_err(|error| {
        BootstrapError::Initialization(format!(
            "the migration destination of bucket {:?} was declared with values it cannot serve: {error:?}",
            table.bucket
        ))
    })?;
    Ok(Arc::new(store))
}

/// The configuration of the destination's S3 client: the same shape the
/// origin assembles in the bootstrap, and -- when the deployment runs the
/// joint budget -- the SAME budget the origin's client draws from, so the
/// two S3 clients of a maintenance move share one admission. Nothing
/// credential-shaped lives in the configuration: the sharing is of the
/// budget, never of the keys.
fn the_destination_s3_config(
    table: &crate::config::S3ContentConfig,
    budget: Option<&crate::upload_budget::UploadBudget>,
) -> hodei_hub_s3::S3BlobConfig {
    // The capability profile is a decision of the configuration, exactly as
    // for the origin; validation refused a foreign name already.
    let profile = table
        .profile
        .as_deref()
        .and_then(hodei_hub_s3::S3BackendProfile::from_name)
        .unwrap_or(hodei_hub_s3::S3BackendProfile::Unknown);
    let mut s3_config = hodei_hub_s3::S3BlobConfig::new(table.bucket.clone()).with_profile(profile);
    if let Some(part_size) = table.part_size {
        s3_config = s3_config.with_part_size(part_size as usize);
    }
    if let Some(parts) = table.max_inflight_parts {
        s3_config = s3_config.with_max_inflight_parts(parts as usize);
    }
    if let Some(threshold) = table.small_object_threshold {
        s3_config = s3_config.with_small_object_threshold(threshold as usize);
    }
    if let Some(shared) = budget.filter(|budget| budget.is_joint()) {
        s3_config = s3_config.with_budget(Arc::new(
            crate::upload_budget::MultipartBudgetAdapter::new(shared.clone()),
        ));
    }
    s3_config
}

/// The profile's graph also carries the IAM policies: the composition
/// root comes in with the graph adapter as provider of the six
/// policy ports and with the Cedar schema store over Dgraph.
pub fn composition_root_for_graph(
    iam: Arc<DgraphIamAdapter>,
    schema_store: Arc<DgraphSchemaStore>,
    authoritative_schema_id: Option<String>,
) -> CompositionRoot {
    CompositionRoot::production_with_authoritative_schema(
        schema_store,
        iam,
        authoritative_schema_id,
    )
}

/// Explicit rejection of a `[database]` that does not declare the graph: the only
/// backend is Dgraph, and any other value (the retired embedded engine
/// included) is rejected by naming it.
///
/// It exists as a named constant because the rejection tests (the real
/// binary boot with `HODEI_DATABASE__DB_TYPE=rocksdb`) need to quote the
/// exact message with which the profile refuses; the path is walked by
/// `AppConfig::validate`, and this one states it.
pub const REFUSAL_MESSAGE: &str = crate::config::REFUSED_DATABASE_TYPE;

/// How often the delivery worker makes a pass. A cadence that is too tight
/// costs the store a count on every tick; one that is too loose leaves the
/// queue's head old. Thirty seconds drains a production queue without
/// leaning on it.
const AUDIT_DELIVERY_CADENCE_SECS: u64 = 30;

/// How long the worker may hold a claimed event without delivering it. When
/// it expires, the event goes back to the market: a dead replica's claim is
/// recovered by the next live one, which is what makes the delivery
/// survive a restart.
const AUDIT_DELIVERY_LEASE_SECS: u64 = 120;

/// How many waiting events ONE pass may carry. A pass that names the whole
/// census on every tick is the failure the pagination refuses: the pass
/// costs the store its page, and the queue beyond it waits for the next
/// tick.
const AUDIT_DELIVERY_PAGE_BUDGET: usize = 200;

/// The durable audit delivery of the profile: the worker that carries the
/// events the catalog left waiting to the sink.
///
/// The ownership is stated, not implied: the worker is **started** here, in
/// the composition, and its claims name **who** holds them (`the_worker`:
/// one identity per replica process). The lease is the recovery: a replica
/// that dies leaves its claims expired, and the next live worker takes the
/// events back and delivers them, without duplicating the delivery (the
/// same `event_id` is the same event). Nothing is ever deleted: the
/// delivered rows stay in the graph as the history, and the recovery of one
/// account's events never touches another account's evidence.
///
/// The worker stops when the process stops: the claims it holds mid-flight
/// expire by lease and are recovered by whoever comes next. An owner that
/// wants it gone earlier calls [`AuditDelivery::stop`], which ends the
/// passes without losing what was already delivered.
pub struct AuditDelivery {
    /// The stop STATE, not just a wake-up: the flag carries the decision, so
    /// a stop that lands while a pass is in flight is never lost with the
    /// waker.
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    stop: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
    worker: String,
}

impl AuditDelivery {
    /// Starts the delivery worker over a dispatcher and its queue.
    ///
    /// Every pass first reads the queue as NUMBERS (how many wait, how old
    /// the oldest wait is, how many retries the worst one spent) and only
    /// then delivers its page: the queue is visible without being listed.
    /// The report of every pass is logged with its three outcomes apart --
    /// delivered, not delivered, uncertain -- because the three are three
    /// facts and saying one for another is a lie about a delivery.
    pub fn start(
        dispatcher: hodei_audit::AuditDispatcher,
        queue: Arc<dyn hodei_audit::AuditOutbox>,
        cadence: std::time::Duration,
    ) -> Self {
        let worker = format!("audit-delivery:{}", std::process::id());
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop_flag_for_task = Arc::clone(&stop_flag);
        let stop_for_task = Arc::clone(&stop);
        let worker_for_task = worker.clone();
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(cadence);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // The stop STATE lives in the flag, and it is read at the
                // door of every pass: a stop that lands while a pass is in
                // flight is honored when the pass ends, without a new pass
                // starting and without the worker ever waiting on a waker
                // that already fired.
                if stop_flag_for_task.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = stop_for_task.notified() => {}
                }
                if stop_flag_for_task.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let now = chrono::Utc::now();
                let Ok(shape) = queue.queue(now).await else {
                    tracing::warn!(
                        worker = %worker_for_task,
                        "the audit delivery queue could not be read"
                    );
                    continue;
                };
                if shape.waiting == 0 {
                    continue;
                }
                tracing::info!(
                    worker = %worker_for_task,
                    waiting = shape.waiting,
                    lag_secs = ?shape.oldest_waiting_secs,
                    max_attempts = shape.max_attempts,
                    "the audit delivery queue has work"
                );
                match dispatcher
                    .dispatch_pending(&worker_for_task, now)
                    .await
                {
                    Ok(report) => {
                        tracing::info!(
                            worker = %worker_for_task,
                            delivered = report.delivered(),
                            not_delivered = report.not_delivered.len(),
                            uncertain = report.uncertain.len(),
                            "the audit delivery pass finished"
                        );
                        for (event_id, detail) in &report.not_delivered {
                            tracing::warn!(
                                worker = %worker_for_task,
                                event_id = %event_id,
                                detail = %detail,
                                "an audit event was not delivered and stays pending"
                            );
                        }
                        for (event_id, detail) in &report.uncertain {
                            tracing::warn!(
                                worker = %worker_for_task,
                                event_id = %event_id,
                                detail = %detail,
                                "an audit event was delivered but its mark was lost: \
                                 it is uncertain and will be redelivered as the same event"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            worker = %worker_for_task,
                            %error,
                            "the audit delivery pass could not run"
                        );
                    }
                }
            }
            tracing::info!(worker = %worker_for_task, "the audit delivery worker stopped");
        });
        Self {
            stop_flag,
            stop,
            task,
            worker,
        }
    }

    /// The identity the worker's claims name: the owner of every lease it
    /// holds.
    pub fn the_worker(&self) -> &str {
        &self.worker
    }

    /// Stops the worker: the pass in flight finishes, and no new pass
    /// starts. The events still claimed recover by lease, as after any
    /// other death.
    ///
    /// The decision is carried by the FLAG, set before the waker fires: a
    /// stop that lands while the worker is inside a pass cannot be lost
    /// with the waker, because the pass that ends reads the flag at the
    /// door of the next one. The notify only wakes a worker parked at the
    /// tick, so the stop does not wait out the cadence.
    pub async fn stop(self) {
        self.stop_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.stop.notify_waiters();
        if let Err(error) = self.task.await {
            if !error.is_panic() {
                tracing::debug!(%error, "the audit delivery worker ended on a cancelled runtime");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::config::DatabaseConfig;
    use crate::upload_budget::{BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits};

    use super::AuditDelivery;
    use super::REFUSAL_MESSAGE;
    use super::the_destination_s3_config;
    use hodei_audit::AuditOutbox as _;

    /// The event of one account, with the account in its tenant: the two
    /// accounts of a recovery never share a trail.
    fn the_event_of(account: &str, event_id: &str) -> hodei_audit::AuditEvent {
        hodei_audit::AuditEvent::new(
            event_id.to_string(),
            hodei_audit::AuditContext::new(
                format!("hrn:hodei:iam:{account}:User/one"),
                account.to_string(),
                "corr-1".to_string(),
            ),
            chrono::Utc::now(),
            "publish",
            "raw/app/one.bin".to_string(),
            Some("sha256:00".to_string()),
            hodei_audit::AuditResult::Allowed,
        )
    }

    /// Waits until the condition holds, letting the spawned worker run
    /// between the polls. A condition that never holds ends the wait.
    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        for _poll in 0..2000 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the wait for {what} ended without the condition");
    }

    /// The started worker carries the waiting events of BOTH accounts to the
    /// sink, exactly once each, and stops when its owner says so: after the
    /// stop, no new pass is made.
    #[tokio::test]
    async fn the_delivery_worker_carries_the_queue_and_stops_when_told() {
        let outbox = Arc::new(hodei_audit::InMemoryAuditOutbox::empty());
        outbox
            .put_pending(&the_event_of("one", "e-one"))
            .await
            .expect("put");
        outbox
            .put_pending(&the_event_of("two", "e-two"))
            .await
            .expect("put");
        let sink = Arc::new(hodei_audit::InMemoryAuditSink::new());
        let dispatcher = hodei_audit::AuditDispatcher::new(outbox.clone(), sink.clone())
            .with_lease(Duration::from_secs(10))
            .with_budget(10);

        let delivery = AuditDelivery::start(dispatcher, outbox.clone(), Duration::from_millis(5));
        assert!(
            delivery.the_worker().starts_with("audit-delivery:"),
            "the owner is stated: {}",
            delivery.the_worker()
        );

        wait_until("the queue drains", || {
            // The in-memory queue answers without awaiting, so a plain read
            // is enough to see it drained.
            outbox.states().iter().all(|(_, state)| state == "delivered")
        })
        .await;
        assert_eq!(sink.len(), 2, "each account's event was delivered once");

        // The stop: the worker ends, and an event that arrives after it is
        // NOT carried by the stopped worker.
        delivery.stop().await;
        outbox
            .put_pending(&the_event_of("one", "e-later"))
            .await
            .expect("put");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let entry = hodei_audit::AuditOutbox::entry(outbox.as_ref(), "e-later")
            .await
            .expect("entry")
            .expect("the entry");
        assert_eq!(
            entry.state,
            hodei_audit::EntryState::Pending,
            "a stopped worker carries nothing else"
        );
    }

    /// The recovery: a replica claimed an event and died before delivering
    /// it. The lease expires, the NEXT worker takes the event back and
    /// delivers it -- once, to the account it belongs to -- and the other
    /// account's already-delivered evidence is exactly as it was.
    #[tokio::test]
    async fn a_dead_replica_claims_are_recovered_by_lease_without_touching_other_evidence() {
        let outbox = Arc::new(hodei_audit::InMemoryAuditOutbox::empty());
        outbox
            .put_pending(&the_event_of("one", "e-recovered"))
            .await
            .expect("put");
        outbox
            .put_pending(&the_event_of("two", "e-other"))
            .await
            .expect("put");

        // The other account's evidence: delivered BEFORE the recovery, by
        // the worker of a life that is over.
        let until = chrono::Utc::now() + chrono::Duration::seconds(10);
        let claimed = hodei_audit::AuditOutbox::claim(
            outbox.as_ref(),
            "e-other",
            "the-previous-replica",
            until,
            chrono::Utc::now(),
        )
        .await
        .expect("claim")
        .expect("the claim");
        hodei_audit::AuditOutbox::mark_delivered(
            outbox.as_ref(),
            "e-other",
            "the-previous-replica",
            chrono::Utc::now(),
        )
        .await
        .expect("mark");
        drop(claimed);

        // The death: the first account's event stays CLAIMED by a replica
        // that never delivered it, under a lease that expires.
        let short_lease = chrono::Utc::now() + chrono::Duration::seconds(1);
        hodei_audit::AuditOutbox::claim(
            outbox.as_ref(),
            "e-recovered",
            "the-dead-replica",
            short_lease,
            chrono::Utc::now(),
        )
        .await
        .expect("claim")
        .expect("the claim");

        // The recovery: a new life of the same machine, a new worker.
        let sink = Arc::new(hodei_audit::InMemoryAuditSink::new());
        let dispatcher = hodei_audit::AuditDispatcher::new(outbox.clone(), sink.clone())
            .with_lease(Duration::from_secs(10))
            .with_budget(10);
        let delivery = AuditDelivery::start(dispatcher, outbox.clone(), Duration::from_millis(5));

        wait_until("the recovery delivers", || {
            outbox
                .states()
                .iter()
                .any(|(id, state)| id == "e-recovered" && state == "delivered")
        })
        .await;
        delivery.stop().await;

        let recovered = hodei_audit::AuditOutbox::entry(outbox.as_ref(), "e-recovered")
            .await
            .expect("entry")
            .expect("the entry");
        assert_eq!(recovered.state, hodei_audit::EntryState::Delivered);
        assert_eq!(
            sink.events()
                .iter()
                .filter(|event| event.event_id == "e-recovered")
                .count(),
            1,
            "the recovery delivered the event exactly once"
        );

        // The other account's evidence is untouched: same state, same
        // delivery moment, and no extra line in the sink.
        let other = hodei_audit::AuditOutbox::entry(outbox.as_ref(), "e-other")
            .await
            .expect("entry")
            .expect("the entry");
        assert_eq!(other.state, hodei_audit::EntryState::Delivered);
        assert!(other.last_error.is_none());
        assert_eq!(other.attempts, 0);
        assert_eq!(
            sink.events()
                .iter()
                .filter(|event| event.event_id == "e-other")
                .count(),
            0,
            "the recovery never redelivered the other account's evidence: its \
             delivery happened in a life this replica was not part of"
        );
    }

    /// A sink that enters visibly and takes its time: the stop lands while
    /// the pass is INSIDE a delivery, which is exactly the moment a waker
    /// alone loses the decision.
    struct SlowSink {
        entered: Arc<std::sync::atomic::AtomicBool>,
    }

    impl hodei_audit::AuditSink for SlowSink {
        fn record(
            &self,
            _event: &hodei_audit::AuditEvent,
        ) -> Result<(), hodei_audit::AuditError> {
            self.entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(120));
            Ok(())
        }
    }

    /// The stop lands DURING a pass in flight: the pass finishes, no new
    /// pass starts, and the worker ENDS -- the stop completes instead of
    /// hanging on a waker that already fired. The timeout is part of the
    /// contract: a stop that cannot finish is the failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_that_lands_inside_a_pass_ends_the_worker_without_hanging() {
        let outbox = Arc::new(hodei_audit::InMemoryAuditOutbox::empty());
        outbox
            .put_pending(&the_event_of("one", "e-flying"))
            .await
            .expect("put");
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(SlowSink {
            entered: Arc::clone(&entered),
        });
        let dispatcher = hodei_audit::AuditDispatcher::new(outbox.clone(), sink)
            .with_lease(Duration::from_secs(30))
            .with_budget(10);
        let delivery = AuditDelivery::start(dispatcher, outbox.clone(), Duration::from_millis(5));

        // The pass is inside the delivery when the stop lands.
        wait_until("the pass enters the sink", || {
            entered.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;

        let stopped =
            tokio::time::timeout(Duration::from_secs(5), delivery.stop()).await;
        assert!(
            stopped.is_ok(),
            "a stop inside a pass must complete, not hang on a lost signal"
        );

        // The pass that was in flight carried its event to the end.
        let entry = hodei_audit::AuditOutbox::entry(outbox.as_ref(), "e-flying")
            .await
            .expect("entry")
            .expect("the entry");
        assert_eq!(
            entry.state,
            hodei_audit::EntryState::Delivered,
            "the pass in flight was finished, not abandoned"
        );
    }

    #[test]
    fn the_refusal_names_the_backend_it_refuses() {
        // The message the rejection test looks for is the same one
        // the validation states: if one changes without the other, boot
        // would refuse with a text nobody expects.
        let database = DatabaseConfig {
            db_type: "rocksdb".to_string(),
        };
        let error = database
            .validate()
            .expect_err("the graph profile refuses a backend that is not the graph");
        let text = error.to_string();
        assert!(text.contains(REFUSAL_MESSAGE), "{text}");
        assert!(text.contains("rocksdb"), "the value is named: {text}");
    }

    #[test]
    fn a_database_declaring_the_graph_validates() {
        DatabaseConfig {
            db_type: "dgraph".to_string(),
        }
        .validate()
        .expect("the graph is the supported backend");
    }

    /// A small deterministic joint budget: two staging sessions, and a
    /// wait of zero so a saturation refuses at once.
    fn a_joint_budget() -> UploadBudget {
        UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024,
                max_payload_bytes: 4096,
                max_in_flight_bytes: 64 * 1024 * 4,
                max_concurrent_uploads: 2,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 1,
            },
            DataPlaneLimits {
                profile: BudgetProfile::Balanced,
                max_concurrent_validations: 1,
                max_multipart_sessions: 2,
                max_multipart_bytes: 1024 * 1024,
                max_maintenance_transfers: 1,
                max_maintenance_bytes: 256 * 1024,
                max_concurrent_per_account: 0,
                max_spool_bytes: 0,
                replicas: 1,
                per_replica_bytes: 64 * 1024 * 4,
            },
        )
    }

    /// The table of a destination, exactly as a configuration declares it.
    fn a_destination_table() -> crate::config::S3ContentConfig {
        crate::config::S3ContentConfig {
            bucket: "the-second-place".to_string(),
            endpoint: Some("localhost:9000".to_string()),
            region: None,
            tls: false,
            profile: Some("garage".to_string()),
            backend_version: None,
            part_size: Some(8 * 1024 * 1024),
            max_inflight_parts: Some(2),
            small_object_threshold: None,
        }
    }

    /// The destination's client carries the deployment's joint budget: the
    /// budget the origin's client already draws. Saturating the sessions
    /// class THROUGH the budget saturates the destination's admission --
    /// the two clients share one budget, and no credential travels in the
    /// configuration the sharing is made with.
    #[test]
    fn the_destination_shares_the_joint_budget_of_the_deployment() {
        let budget = a_joint_budget();
        let table = a_destination_table();
        let config = the_destination_s3_config(&table, Some(&budget));

        let injected = config
            .budget
            .clone()
            .expect("the joint budget travels to the destination's client");
        // Both staging sessions of the shared class are taken THROUGH the
        // deployment's budget...
        let first = budget.try_multipart_session();
        let second = budget.try_multipart_session();
        assert!(first.is_ok() && second.is_ok(), "the class admits its own");
        // ...and the destination's admission, built from the same budget,
        // finds the class saturated: one admission, two clients.
        assert!(
            injected.try_open_session().is_none(),
            "the destination draws the same saturated sessions class: the budget is shared"
        );
    }

    /// A deployment that does not run the joint budget shares nothing:
    /// the destination keeps the standalone shape, its sessions bounded
    /// only by its own parts-in-flight, exactly as before.
    #[test]
    fn a_standalone_budget_is_never_injected_into_the_destination() {
        let budget = UploadBudget::for_body_limit(1024 * 1024);
        let table = a_destination_table();
        let config = the_destination_s3_config(&table, Some(&budget));
        assert!(
            config.budget.is_none(),
            "the standalone budget is not a joint one: the destination keeps its own shape"
        );
        let config = the_destination_s3_config(&table, None);
        assert!(config.budget.is_none(), "no budget, no injection");
        assert_eq!(config.bucket, "the-second-place");
        assert_eq!(config.part_size, 8 * 1024 * 1024);
        assert_eq!(config.max_inflight_parts, 2);
    }
}
