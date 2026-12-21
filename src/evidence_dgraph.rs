//! The reader of the accepted evidence, over the Dgraph evidence store.
//!
//! Like its embedded counterpart, the adapter is a bridge and not a new
//! store: it reads through the port of the domain and decides nothing. The
//! account is part of the question (the store filters by it), and a store
//! that cannot answer is an error, never an empty list: an empty answer
//! would read as "no evidence" and a trust decision would be taken on it.

use async_trait::async_trait;
use hodei_evidence::application::projection::project_stream_via_frontier;
use hodei_evidence::domain::evidence::EvidenceRecord;
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence_storage::{
    DgraphEventLedger, DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
use hodei_graph_client::GraphClient;
use kernel::Hrn;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::evidence::{EvidenceReader, EvidenceStoreError};

/// The consumer of the evidence projection (HSP-589): the durable
/// checkpoint of this consumer, per account stream, is the position
/// the knowledge query reports against the ledger head.
pub const EVIDENCE_PROJECTOR_CONSUMER: &str = "evidence-graph-projector";

/// How often the projector wakes to catch the registered streams up.
/// A projection pass that finds nothing new is one ledger read per
/// stream; the interval bounds how long an admission stays invisible
/// to the graph, and the query declares the lag while it lasts.
const PROJECTOR_INTERVAL: Duration = Duration::from_secs(1);

/// The account streams the projector has been told about.
///
/// A stream is discovered server-side, never declared by a client:
/// an admission registers its (verified) account, and so does a
/// knowledge query -- the first read after a restart re-registers the
/// account, and the projector resumes from the durable checkpoint
/// instead of replaying the ledger. An account nobody admitted or
/// queried for has no stream to project, which is the closed default:
/// nothing is projected for a tenant the deployment never served.
#[derive(Debug, Default)]
pub struct ProjectionStreams {
    streams: Mutex<BTreeSet<String>>,
}

impl ProjectionStreams {
    /// An empty registry: no stream is projected until one is named.
    pub fn new() -> Self {
        Self::default()
    }

    /// Names the stream of one account for projection.
    pub fn register(&self, account: &str) {
        if let Ok(mut streams) = self.streams.lock() {
            streams.insert(format!("tenant-{account}"));
        }
    }

    /// The streams named so far, in order.
    fn snapshot(&self) -> Vec<String> {
        self.streams
            .lock()
            .map(|streams| streams.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Spawns the evidence projector (HSP-589): the loop that carries the
/// accepted evidence of every registered account stream from its
/// ledger into the graph, through the frontier.
///
/// The frontier commits each changeset and the checkpoint in ONE
/// transaction, keyed by the delivery identity (consumer, stream,
/// position, event id): a restart resumes at the durable checkpoint,
/// a re-delivered event answers with its committed receipt instead of
/// writing twice, and two replicas racing the same stream serialize
/// on the checkpoint guard. The projector itself is the pure
/// [`hodei_evidence::EvidenceGraphProjector`] the rebuild replays, so
/// the live graph and a rebuild are the same projection said twice.
///
/// There is no external projector in the canonical deployment to
/// document instead: before HSP-589 nothing spawned this loop, and
/// the graph only moved when a caller replayed the ledger by hand.
/// Activation is the graph profile's knowledge wiring itself -- when
/// the profile mounts, the projector runs; observation is the
/// projection position the knowledge query carries (checkpoint,
/// ledger head and lag, HSP-589 AC2).
pub fn spawn_evidence_projector(
    client: Arc<GraphClient>,
    frontier: Arc<DgraphProjectionFrontier>,
    evidence: Arc<dyn EvidenceStore>,
    streams: Arc<ProjectionStreams>,
) {
    // The supervisor (HSP-589): the projector loop runs as a worker
    // under watch. An unsupervised spawn that panics -- or simply
    // ends -- would stop the projection silently until the process
    // restarts, with the query declaring a growing lag nobody
    // attends. Here the end of the worker, panic or clean exit, is
    // logged and the loop is relaunched; the durable checkpoint
    // guarantees the relaunch resumes without duplicating a fact
    // (the frontier deduplicates by delivery).
    tokio::spawn(async move {
        loop {
            let worker = tokio::spawn(projector_loop(
                client.clone(),
                frontier.clone(),
                evidence.clone(),
                streams.clone(),
            ));
            match worker.await {
                Ok(()) => {
                    tracing::warn!("the evidence projector loop ended; restarting it");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "the evidence projector loop panicked or was cancelled; restarting it"
                    );
                }
            }
            // A breath before relaunching: a worker that dies
            // instantly and deterministically must stay visible in
            // the log without spinning on it.
            tokio::time::sleep(PROJECTOR_INTERVAL).await;
        }
    });
}

/// The projector loop itself: one catch-up pass per registered stream
/// per interval. Run under the supervisor in
/// [`spawn_evidence_projector`], never bare.
async fn projector_loop(
    client: Arc<GraphClient>,
    frontier: Arc<DgraphProjectionFrontier>,
    evidence: Arc<dyn EvidenceStore>,
    streams: Arc<ProjectionStreams>,
) {
    let projector = hodei_evidence::EvidenceGraphProjector::new();
    let mut tick = tokio::time::interval(PROJECTOR_INTERVAL);
    loop {
        tick.tick().await;
        for stream in streams.snapshot() {
            let Some(account) = stream.strip_prefix("tenant-") else {
                continue;
            };
            let ledger = match DgraphEventLedger::open(client.clone(), account).await {
                Ok(ledger) => ledger,
                Err(error) => {
                    tracing::warn!(%stream, %error, "the evidence projector could not open the ledger");
                    continue;
                }
            };
            match project_stream_via_frontier::<
                DgraphEventLedger,
                hodei_evidence::EvidenceGraphProjector,
                DgraphProjectionFrontier,
            >(
                &ledger,
                &projector,
                frontier.as_ref(),
                evidence.as_ref(),
                EVIDENCE_PROJECTOR_CONSUMER,
                &stream,
            )
            .await
            {
                Ok(report) if report.events_read > 0 => {
                    tracing::debug!(
                        %stream,
                        events_read = report.events_read,
                        events_applied = report.events_applied,
                        checkpoint = report.checkpoint,
                        "the evidence projector caught a stream up"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    // The checkpoint did not move: the lag stays
                    // visible to the query and the next pass tries
                    // the same event again.
                    tracing::warn!(%stream, %error, "the evidence projector could not project");
                }
            }
        }
    }
}

/// The reader of the accepted evidence, over Dgraph.
pub struct DgraphEvidenceReader {
    store: Arc<DgraphEvidenceStore>,
}

impl DgraphEvidenceReader {
    /// A reader over a store.
    pub fn new(store: Arc<DgraphEvidenceStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl EvidenceReader for DgraphEvidenceReader {
    async fn evidence_of_subject(
        &self,
        account: &str,
        subject: &Hrn,
    ) -> Result<Vec<EvidenceRecord>, EvidenceStoreError> {
        self.store
            .evidence_of_subject(account, subject)
            .await
            .map_err(|error| EvidenceStoreError::Unavailable(error.to_string()))
    }
}

/// The reader of the accepted evidence, over a store.
pub fn reader_over(store: Arc<DgraphEvidenceStore>) -> Arc<DgraphEvidenceReader> {
    Arc::new(DgraphEvidenceReader::new(store))
}

/// The evidence reader of the graph profile (HSP-314 F3b-1): the reader is
/// [`DgraphEvidenceReader`] over the evidence store of the SAME alpha the
/// rest of the profile uses. The store is opened through the versioned
/// schema guard, so a server this binary cannot speak to stops the boot.
pub async fn wire_graph_evidence_reader(
    state: crate::app_state::AppState,
    graph: &crate::profile::GraphAuthority,
    config: &crate::config::AppConfig,
) -> Result<crate::app_state::AppState, Box<dyn std::error::Error + Send + Sync>> {
    let store = DgraphEvidenceStore::open(graph.client.clone())
        .await
        .map_err(|error| format!("the evidence reader could not open: {error}"))?;
    let store = Arc::new(store);
    // The same store admits execution receipts (HSP-37): one authority for
    // what is read and what is written.
    let ingestor = Arc::new(crate::execution_receipt::ReceiptIngestor::new(
        store.clone(),
        graph.client.clone(),
    ));
    // The knowledge surface reads the same evidence and the same graph,
    // over the content store of the deployment. Its producer profiles
    // are wired empty: the deployment names its producers on purpose,
    // and a registry that was never written refuses every admission
    // closed.
    let blob = match crate::resolution::the_content_store(&state) {
        Ok(store) => store.clone(),
        Err(_) => {
            return Err(
                "the knowledge surface needs the content store of the deployment wired".into(),
            )
        }
    };
    // The deployment collector (HSP-475) is the one producer the
    // deployment may profile by configuration: when it is enabled,
    // its principal is admitted for deployment observations only,
    // with the verification the server fixes. When it is not, the
    // registry stays empty — the default that refuses every
    // admission closed.
    let deployments = &config.deployments;
    let profiles = if deployments.enabled {
        hodei_evidence::application::admission_profile::AdmissionProfileRegistry::new(vec![
            hodei_evidence::application::admission_profile::ProducerProfile {
                principal: deployments.the_principal(),
                allowances: vec![
                    hodei_evidence::application::admission_profile::AdmissionAllowance::observed_deployment(
                    ),
                ],
            },
        ])
    } else {
        hodei_evidence::application::admission_profile::AdmissionProfileRegistry::default()
    };
    let deployment_inventory = deployments.enabled.then(|| {
        crate::handlers::knowledge::DeploymentInventoryScope {
            cluster: deployments.cluster_id.clone(),
            namespaces: deployments.namespaces.clone(),
            ttl_secs: deployments.ttl_secs,
        }
    });
    // The evidence projector (HSP-589): the loop that carries accepted
    // evidence from each account's ledger into the graph, checkpointed
    // durably in the frontier. It runs with the profile -- an admission
    // or a query registers its account stream -- and the knowledge
    // surface reads its position back for every answer, so a lagging
    // projection is declared instead of read as absence. A frontier
    // that cannot open stops the boot, like every store of the profile:
    // a knowledge surface whose graph silently never moves is worse
    // than none.
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(graph.client.clone(), graph.tenant.as_str())
            .await
            .map_err(|error| format!("the evidence projection frontier could not open: {error}"))?,
    );
    let projection_streams = Arc::new(ProjectionStreams::new());
    let evidence_port: Arc<dyn EvidenceStore> = store.clone();
    spawn_evidence_projector(
        graph.client.clone(),
        frontier.clone(),
        evidence_port,
        projection_streams.clone(),
    );
    tracing::info!(
        consumer = EVIDENCE_PROJECTOR_CONSUMER,
        "the evidence projector is running with the graph profile"
    );
    // The renewable deployment presence (HSP-590): one registry the
    // collector heartbeats into and both durable views read — the
    // runtime-observations API and the graph freshness — so a
    // stable deployment stays valid past its first TTL and every
    // view expires at the same instant when confirmations stop.
    let deployment_presence = Arc::new(crate::deployment_collector::DeploymentPresence::new());
    let knowledge = Arc::new(crate::handlers::knowledge::KnowledgeStores {
        evidence: store.clone(),
        graph: Arc::new(DgraphGraphStore::new(graph.client.clone())),
        client: graph.client.clone(),
        blob: blob.clone(),
        profiles: profiles.clone(),
        deployment_inventory,
        projection_streams,
        projection_frontier: frontier,
        presence: deployment_presence.clone(),
    });
    if deployments.enabled {
        // A collector that cannot resolve how it authenticates stops
        // the boot: announcing an inventory it cannot take is worse
        // than none. The poll itself never stops the service.
        let connection = crate::deployment_collector::resolve_kube_connection(deployments)
            .map_err(|error| format!("the deployment collector cannot resolve its connection: {error}"))?;
        let kube_client = crate::deployment_collector::KubeClient::new(connection)
            .map_err(|error| format!("the deployment collector cannot build its client: {error}"))?;
        let ingestor = Arc::new(crate::deployment_collector::DeploymentIngestor::new(
            store.clone(),
            graph.client.clone(),
            blob.clone(),
            profiles,
            deployments.the_principal(),
            deployments.account.clone(),
            deployments.region.clone(),
            std::time::Duration::from_secs(deployments.ttl_secs),
        ));
        let collector = crate::deployment_collector::DeploymentCollector::with_presence(
            kube_client,
            ingestor,
            deployments,
            deployment_presence.clone(),
        );
        crate::deployment_collector::spawn_deployment_collector(
            collector,
            std::time::Duration::from_secs(deployments.poll_interval_secs),
        );
        tracing::info!(
            cluster = %deployments.cluster_id,
            namespaces = ?deployments.namespaces,
            poll_interval_secs = deployments.poll_interval_secs,
            ttl_secs = deployments.ttl_secs,
            "the deployment collector is polling the Kubernetes API"
        );
    }
    Ok(state
        .with_evidence_store(reader_over(store))
        .with_receipt_ingestor(ingestor)
        .with_knowledge(knowledge))
}
