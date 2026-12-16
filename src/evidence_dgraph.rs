//! The reader of the accepted evidence, over the Dgraph evidence store.
//!
//! Like its embedded counterpart, the adapter is a bridge and not a new
//! store: it reads through the port of the domain and decides nothing. The
//! account is part of the question (the store filters by it), and a store
//! that cannot answer is an error, never an empty list: an empty answer
//! would read as "no evidence" and a trust decision would be taken on it.

use async_trait::async_trait;
use hodei_evidence::domain::evidence::EvidenceRecord;
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence_storage::{DgraphEvidenceStore, DgraphGraphStore};
use kernel::Hrn;
use std::sync::Arc;

use crate::evidence::{EvidenceReader, EvidenceStoreError};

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
    let knowledge = Arc::new(crate::handlers::knowledge::KnowledgeStores {
        evidence: store.clone(),
        graph: Arc::new(DgraphGraphStore::new(graph.client.clone())),
        client: graph.client.clone(),
        blob: blob.clone(),
        profiles: profiles.clone(),
        deployment_inventory,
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
        let collector = crate::deployment_collector::DeploymentCollector::new(
            kube_client,
            ingestor,
            deployments,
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
