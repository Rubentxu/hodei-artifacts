//! The Kubernetes deployment collector (HSP-475): the inventory of
//! which artifact digest each Deployment is actually running.
//!
//! The collector polls the Kubernetes API of the declared namespaces
//! (list only — never watch, never secrets, never environment) and
//! admits one [`DeploymentObservation`] per (Deployment, container)
//! whose digest a running pod resolved. The digest is accredited
//! **only** from the pod's `imageID`; the spec image is recorded
//! verbatim and accredits nothing by itself.
//!
//! # Atomicity per namespace
//!
//! A poll of one namespace fetches deployments, replicasets and pods
//! completely (paginated) before admitting or withdrawing anything.
//! If any list fails, that namespace admits and withdraws nothing in
//! that cycle: a partial listing must never read as an absence.
//! Withdrawals happen only against a complete successful listing in
//! which the deployment is absent (or its digest changed).
//!
//! # Withdrawal, expiry and the v1 limitation
//!
//! When a deployment disappears or its digest changes, the collector
//! first admits a `withdrawn` observation carrying the old claim
//! (revising the previous record through its external identity) and
//! then withdraws that withdrawal's graph support
//! (`EvidenceIngestion::withdraw_support`): the net is an edge with
//! no support from this producer, and both steps stay in the history.
//!
//! An observation that merely **expires** (`valid_to`) does not
//! withdraw its edge in this version: the freshness dimension
//! declares the support expired and the edge remains until a
//! withdrawal arrives. The collector keeps its tracked state in
//! memory, so a deployment that disappears while the service is down
//! is not withdrawn by the restarted collector; it expires instead,
//! and says so.
//!
//! # Renewable presence, immutable fact (HSP-590)
//!
//! The admitted observation is the immutable fact: it fixes what was
//! first seen, and unchanged polls never churn it with a new content
//! evidence. Whether the deployment is *still* confirmed present is
//! a separate, renewable datum ([`DeploymentPresence`]): the
//! collector keeps it current with a bounded heartbeat stored
//! before the current validity runs out — when the next scheduled
//! poll would land at or after expiry — and never on a failed or
//! absent poll. Both durable views extend the fact by the presence
//! (the runtime-observations API the observation, the graph
//! freshness the record) and judge expiry with the one shared rule
//! (`hodei_evidence::application::knowledge::validity_expired`), so a
//! stable deployment stays valid past its first TTL and, when
//! confirmations stop, both views expire at the same instant.
//! Presence is process-local, shared in-process with the readers:
//! a restart loses the overlay and both views fall back to the
//! admitted fact's expiry until the restarted collector re-confirms
//! on its next poll — the same declared limitation as the tracked
//! state above. Re-confirming on the *existing* admitted record
//! after a restart would need a lookup of that record by claim
//! (a new sink/search port): deliberately not done (HSP-590
//! amendment), so the first poll after a restart re-admits instead.
//!
//! # Writes per period, worst case (HSP-590)
//!
//! Nominal (TTL 300 s, poll 60 s): one content admission for the
//! first observation and at most one heartbeat per validity
//! window. Outside that configuration the bounds are: at most one
//! heartbeat per tracked deployment per poll (a missing presence
//! re-heartbeats against the fact's expiry), and content
//! re-admissions only when the material fingerprint changes or on
//! the first poll after a restart — never for timestamps alone.
//!
//! Admission is fail-closed through the producer profile: without an
//! allowance for `DeploymentObservation` under the collector
//! principal, nothing is admitted and nothing is withdrawn.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use hodei_evidence::application::admission_profile::{
    AdmissionAllowance, AdmissionProfileRegistry, ProfileDecision,
};
use hodei_evidence::application::knowledge::validity_expired;
use hodei_evidence::domain::standards::deployment_observation::{
    DEPLOYMENT_OBSERVATION_SCHEMA, DEPLOYMENT_OBSERVATION_SCHEMA_VERSION, DeploymentObservation,
    DeploymentObservationError, DeploymentObservationState, DeploymentOwner,
    digest_from_image_id, provenance_for,
};
use hodei_evidence::{
    ContentDigest, EvidenceIngestion, EvidenceRecord, EvidenceType, EvidenceVerification,
    IngestionEnvelope, IngestionOutcome, IngestionRequest, NodeKind, Normalization, Producer,
    RelationClaim, RelationType, SourceRef,
};
use hodei_evidence::ports::{ContentStore, EvidenceStore, StoreError};
use hodei_evidence_storage::{
    DgraphEventLedger, DgraphEvidenceStore, HmacEnvelopeAuthenticator, ProducerCredentials,
};
use hodei_graph_client::GraphClient;
use hodei_hub::blob::{BlobError, BlobStore};
use kernel::Hrn;
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::config::DeploymentsConfig;

/// The producer identifier the collector admits under.
pub const DEPLOYMENT_COLLECTOR_PRODUCER_ID: &str = "k8s-deployment-collector";

/// The kind of the collector producer.
pub const DEPLOYMENT_COLLECTOR_PRODUCER_KIND: &str = "connector";

/// The normalizer that read a deployment observation.
pub const DEPLOYMENT_OBSERVATION_NORMALIZER: &str = "hodei-deployment-observation";

/// The version of that normalizer.
pub const DEPLOYMENT_OBSERVATION_NORMALIZER_VERSION: &str = "1.0.0";

/// The in-cluster service-account token path, by Kubernetes default.
const IN_CLUSTER_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

/// The in-cluster CA bundle path, by Kubernetes default.
const IN_CLUSTER_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";

/// Why a collector step failed. Values that may carry credentials
/// (the token, the kubeconfig) are never echoed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CollectorError {
    /// The connection could not be resolved from the configuration.
    #[error("the Kubernetes connection could not be resolved: {0}")]
    Connection(String),
    /// The API answered a non-success status for a path.
    #[error("the Kubernetes API answered status {status} for {path}")]
    Api {
        /// The HTTP status.
        status: u16,
        /// The request path (no query, no credentials).
        path: String,
    },
    /// The request never got an answer.
    #[error("the Kubernetes API request failed: {0}")]
    Transport(String),
    /// A list page could not be read as the API writes it.
    #[error("a Kubernetes list could not be read: {0}")]
    Decode(String),
    /// The producer profile does not admit this collector (fail-closed).
    #[error("the producer profile does not admit the deployment collector")]
    RefusedProfile,
    /// An observation does not satisfy its own contract.
    #[error("the deployment observation is not valid: {0}")]
    Observation(#[from] DeploymentObservationError),
    /// The evidence pipeline could not carry the delivery.
    #[error("the evidence pipeline is not available: {0}")]
    Store(String),
    /// A value could not be used as the contract requires.
    #[error("the deployment observation could not be used: {0}")]
    Invalid(String),
}

/// How to reach the Kubernetes API: server, bearer token and the CA
/// that signs it, when one was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KubeConnection {
    /// The API server base URL, without a trailing slash.
    pub server: String,
    /// The bearer token. Never logged, never echoed in errors.
    pub token: String,
    /// The CA bundle (PEM) that signs the API server, when declared.
    pub ca_pem: Option<String>,
}

fn yaml_get<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    value.as_mapping().and_then(|map| map.get(serde_yaml::Value::String(key.to_string())))
}

fn yaml_str(value: &serde_yaml::Value, key: &str) -> Option<String> {
    yaml_get(value, key).and_then(|v| v.as_str().map(str::to_string))
}

fn yaml_named<'a>(root: &'a serde_yaml::Value, section: &str, name: &str) -> Option<&'a serde_yaml::Value> {
    let entries = yaml_get(root, section)?.as_sequence()?;
    entries.iter().find(|entry| yaml_str(entry, "name").as_deref() == Some(name))
}

/// Resolves the API connection from the deployment configuration:
/// a kubeconfig (server, CA and bearer token of the chosen context)
/// or the in-cluster service-account files. Client certificates and
/// exec credential plugins are refused explicitly in v1: a collector
/// that cannot say how it authenticates must not guess.
pub fn resolve_kube_connection(config: &DeploymentsConfig) -> Result<KubeConnection, CollectorError> {
    match &config.kubeconfig {
        Some(path) => resolve_from_kubeconfig(path, config.kubeconfig_context.as_deref()),
        None => resolve_in_cluster(config),
    }
}

fn resolve_from_kubeconfig(
    path: &str,
    context_name: Option<&str>,
) -> Result<KubeConnection, CollectorError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| CollectorError::Connection(format!("cannot read the kubeconfig: {error}")))?;
    let root: serde_yaml::Value = serde_yaml::from_str(&text)
        .map_err(|error| CollectorError::Connection(format!("the kubeconfig is not YAML: {error}")))?;
    let context_name = context_name
        .map(str::to_string)
        .or_else(|| yaml_str(&root, "current-context"))
        .ok_or_else(|| {
            CollectorError::Connection("the kubeconfig names no context and none was chosen".into())
        })?;
    let context = yaml_named(&root, "contexts", &context_name)
        .and_then(|entry| yaml_get(entry, "context"))
        .ok_or_else(|| {
            CollectorError::Connection(format!("the kubeconfig context {context_name} is absent"))
        })
        .cloned()
        .unwrap_or_default();
    let cluster_name = yaml_str(&context, "cluster").ok_or_else(|| {
        CollectorError::Connection("the chosen kubeconfig context names no cluster".into())
    })?;
    let user_name = yaml_str(&context, "user").ok_or_else(|| {
        CollectorError::Connection("the chosen kubeconfig context names no user".into())
    })?;
    let cluster = yaml_named(&root, "clusters", &cluster_name)
        .and_then(|entry| yaml_get(entry, "cluster"))
        .cloned()
        .unwrap_or_default();
    let server = yaml_str(&cluster, "server")
        .ok_or_else(|| CollectorError::Connection("the kubeconfig cluster names no server".into()))?
        .trim_end_matches('/')
        .to_string();
    let ca_pem = match yaml_str(&cluster, "certificate-authority") {
        Some(ca_path) => Some(
            std::fs::read_to_string(&ca_path).map_err(|error| {
                CollectorError::Connection(format!("cannot read the cluster CA: {error}"))
            })?,
        ),
        None => match yaml_str(&cluster, "certificate-authority-data") {
            Some(encoded) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map_err(|_| CollectorError::Connection("the cluster CA data is not base64".into()))?;
                Some(String::from_utf8(bytes).map_err(|_| {
                    CollectorError::Connection("the cluster CA data is not PEM text".into())
                })?)
            }
            None => None,
        },
    };
    let user = yaml_named(&root, "users", &user_name)
        .and_then(|entry| yaml_get(entry, "user"))
        .cloned()
        .unwrap_or_default();
    let token = yaml_str(&user, "token").ok_or_else(|| {
        CollectorError::Connection(
            "the kubeconfig user carries no bearer token; client certificates and exec \
             credential plugins are not supported in v1"
                .into(),
        )
    })?;
    Ok(KubeConnection {
        server,
        token,
        ca_pem,
    })
}

fn resolve_in_cluster(config: &DeploymentsConfig) -> Result<KubeConnection, CollectorError> {
    let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
        CollectorError::Connection(
            "no kubeconfig is declared and KUBERNETES_SERVICE_HOST is absent (not in-cluster)".into(),
        )
    })?;
    let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".to_string());
    let token_path = config
        .sa_token_path
        .clone()
        .unwrap_or_else(|| IN_CLUSTER_TOKEN_PATH.to_string());
    let token = std::fs::read_to_string(&token_path)
        .map_err(|error| {
            CollectorError::Connection(format!("cannot read the service-account token: {error}"))
        })?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(CollectorError::Connection(
            "the service-account token file is empty".into(),
        ));
    }
    let ca_pem = std::fs::read_to_string(IN_CLUSTER_CA_PATH).ok();
    Ok(KubeConnection {
        server: format!("https://{host}:{port}"),
        token,
        ca_pem,
    })
}

/// The minimal Kubernetes list client: bearer-authenticated GETs with
/// `limit`/`continue` pagination. It reads lists and nothing else.
pub struct KubeClient {
    http: reqwest::Client,
    server: String,
    token: String,
}

impl KubeClient {
    /// A client over a resolved connection. A declared CA is pinned
    /// as a root: a collector that trusts any signer for its API
    /// server would accredit whatever answered.
    pub fn new(connection: KubeConnection) -> Result<Self, CollectorError> {
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(30));
        if let Some(ca_pem) = &connection.ca_pem {
            let certificate = reqwest::Certificate::from_pem(ca_pem.as_bytes()).map_err(|error| {
                CollectorError::Connection(format!("the cluster CA is not a PEM certificate: {error}"))
            })?;
            builder = builder.add_root_certificate(certificate);
        }
        let http = builder
            .build()
            .map_err(|error| CollectorError::Connection(format!("the Kubernetes client cannot be built: {error}")))?;
        Ok(Self {
            http,
            server: connection.server.trim_end_matches('/').to_string(),
            token: connection.token,
        })
    }

    /// Lists every item of `path`, following `continue` tokens at
    /// `limit=100` until the API says there are no more. Returns the
    /// items and the `resourceVersion` of the first page.
    pub async fn list_all<T>(&self, path: &str) -> Result<(Vec<T>, Option<String>), CollectorError>
    where
        T: serde::de::DeserializeOwned + Default,
    {
        let mut items: Vec<T> = Vec::new();
        let mut list_resource_version: Option<String> = None;
        let mut continuation: Option<String> = None;
        for _ in 0..1000 {
            let mut request = self
                .http
                .get(format!("{}{}", self.server, path))
                .bearer_auth(&self.token)
                .query(&[("limit", "100")]);
            if let Some(token) = &continuation {
                request = request.query(&[("continue", token)]);
            }
            let response = request
                .send()
                .await
                .map_err(|error| CollectorError::Transport(error.to_string()))?;
            let status = response.status().as_u16();
            if !response.status().is_success() {
                return Err(CollectorError::Api {
                    status,
                    path: path.to_string(),
                });
            }
            let page: KubeList<T> = response
                .json()
                .await
                .map_err(|error| CollectorError::Decode(error.to_string()))?;
            if list_resource_version.is_none() {
                list_resource_version = page.metadata.resource_version;
            }
            items.extend(page.items);
            continuation = page
                .metadata
                .continue_token
                .filter(|token| !token.is_empty());
            if continuation.is_none() {
                return Ok((items, list_resource_version));
            }
        }
        Err(CollectorError::Decode(
            "pagination did not terminate".to_string(),
        ))
    }
}

/// One page of a Kubernetes list, as the API writes it.
#[derive(Debug, Clone, Deserialize)]
pub struct KubeList<T> {
    /// The list metadata (`resourceVersion`, `continue`).
    #[serde(default)]
    pub metadata: ListMeta,
    /// The items of this page.
    #[serde(default)]
    pub items: Vec<T>,
}

/// The metadata of a list page.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ListMeta {
    /// `metadata.resourceVersion`.
    #[serde(rename = "resourceVersion")]
    pub resource_version: Option<String>,
    /// `metadata.continue`: the token of the next page, when any.
    #[serde(rename = "continue")]
    pub continue_token: Option<String>,
}

/// The part of `metadata` the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ObjectMetaWire {
    /// `metadata.name`.
    pub name: String,
    /// `metadata.namespace`.
    pub namespace: Option<String>,
    /// `metadata.uid`.
    pub uid: Option<String>,
    /// `metadata.generation`.
    pub generation: Option<u64>,
    /// `metadata.resourceVersion`.
    #[serde(rename = "resourceVersion")]
    pub resource_version: Option<String>,
    /// `metadata.labels`.
    pub labels: Option<BTreeMap<String, String>>,
    /// `metadata.annotations`.
    pub annotations: Option<BTreeMap<String, String>>,
    /// `metadata.ownerReferences`.
    #[serde(rename = "ownerReferences")]
    pub owner_references: Option<Vec<OwnerReferenceWire>>,
}

/// One `ownerReference` of an object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OwnerReferenceWire {
    /// The kind of the owner (`Deployment`, `ReplicaSet`, ...).
    pub kind: String,
    /// The name of the owner.
    pub name: String,
    /// Whether this reference controls the object.
    pub controller: Option<bool>,
}

/// A Deployment, in the part the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DeploymentWire {
    /// `metadata`.
    pub metadata: ObjectMetaWire,
    /// `spec`.
    pub spec: Option<DeploymentSpecWire>,
}

/// The spec of a Deployment.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DeploymentSpecWire {
    /// `spec.template`.
    pub template: Option<PodTemplateWire>,
}

/// A pod template.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PodTemplateWire {
    /// `metadata`.
    pub metadata: Option<ObjectMetaWire>,
    /// `spec`.
    pub spec: Option<PodSpecWire>,
}

/// A pod spec, in the part the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PodSpecWire {
    /// `containers`.
    pub containers: Vec<ContainerWire>,
}

/// One container of a pod template.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ContainerWire {
    /// `name`.
    pub name: String,
    /// `image`, verbatim.
    pub image: Option<String>,
}

/// A ReplicaSet, in the part the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReplicaSetWire {
    /// `metadata`.
    pub metadata: ObjectMetaWire,
}

/// A pod, in the part the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PodWire {
    /// `metadata`.
    pub metadata: ObjectMetaWire,
    /// `spec`.
    pub spec: Option<PodSpecWire>,
    /// `status`.
    pub status: Option<PodStatusWire>,
}

/// The status of a pod, in the part the collector reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PodStatusWire {
    /// `status.containerStatuses`.
    #[serde(rename = "containerStatuses")]
    pub container_statuses: Vec<ContainerStatusWire>,
}

/// One container status of a pod.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ContainerStatusWire {
    /// `name`.
    pub name: String,
    /// `image`: the digest of the image *config*. Never accredited.
    pub image: Option<String>,
    /// `imageID`: `<registry>@sha256:<hex>`. The only accredited form.
    #[serde(rename = "imageID")]
    pub image_id: Option<String>,
}

/// The repository path of an image reference, without its registry
/// host: the first `/`-segment is the host when it carries a `.` or
/// a `:` (a port) or is `localhost`, by the usual convention.
pub fn image_repository_path(image_id: &str) -> String {
    let before = image_id
        .rsplit_once('@')
        .map(|(before, _)| before)
        .unwrap_or(image_id);
    match before.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            rest.to_string()
        }
        _ => before.to_string(),
    }
}

fn owned_by_deployment(meta: &ObjectMetaWire) -> Option<String> {
    let references: &[OwnerReferenceWire] = meta.owner_references.as_deref().unwrap_or(&[]);
    references
        .iter()
        .find(|reference| reference.kind == "Deployment" && reference.controller == Some(true))
        .or_else(|| references.iter().find(|reference| reference.kind == "Deployment"))
        .map(|reference| reference.name.clone())
}

fn owner_facts(deployment: &DeploymentWire) -> DeploymentOwner {
    let labels = deployment.metadata.labels.as_ref();
    let annotations = deployment.metadata.annotations.as_ref();
    let label = |key: &str| labels.and_then(|map| map.get(key)).cloned();
    let annotation = |key: &str| annotations.and_then(|map| map.get(key)).cloned();
    DeploymentOwner {
        app_name: label("app.kubernetes.io/name"),
        instance: label("app.kubernetes.io/instance"),
        managed_by: label("app.kubernetes.io/managed-by"),
        helm_release: annotation("meta.helm.sh/release-name"),
        helm_namespace: annotation("meta.helm.sh/release-namespace"),
    }
}

/// Maps the complete lists of one namespace into the observations
/// they accredit. A (Deployment, container) is mapped only when
/// exactly one digest is resolved by its pods' `imageID`s: no running
/// pod resolves nothing, and pods that disagree resolve nothing
/// either — the distance is declared in the log, never papered over
/// by picking one.
///
/// `first_seen_at` is set to `now` here; the collector replaces it
/// with the tracked first sighting when the same digest continues.
#[allow(clippy::too_many_arguments)]
pub fn map_namespace(
    cluster: &str,
    namespace: &str,
    deployments: &[DeploymentWire],
    replicasets: &[ReplicaSetWire],
    pods: &[PodWire],
    list_resource_version: Option<&str>,
    now: DateTime<Utc>,
    ttl: Duration,
) -> Vec<DeploymentObservation> {
    // ReplicaSet -> Deployment, by ownerReferences.
    let mut deployment_of_replicaset: BTreeMap<String, String> = BTreeMap::new();
    for replicaset in replicasets {
        if let Some(deployment) = owned_by_deployment(&replicaset.metadata) {
            deployment_of_replicaset.insert(replicaset.metadata.name.clone(), deployment);
        }
    }
    // Pod -> Deployment, through its ReplicaSet.
    let mut pods_by_deployment: BTreeMap<String, Vec<&PodWire>> = BTreeMap::new();
    for pod in pods {
        let references: &[OwnerReferenceWire] =
            pod.metadata.owner_references.as_deref().unwrap_or(&[]);
        let Some(replicaset) = references
            .iter()
            .find(|reference| reference.kind == "ReplicaSet" && reference.controller == Some(true))
            .or_else(|| references.iter().find(|reference| reference.kind == "ReplicaSet"))
        else {
            continue;
        };
        let Some(deployment) = deployment_of_replicaset.get(&replicaset.name) else {
            continue;
        };
        pods_by_deployment
            .entry(deployment.clone())
            .or_default()
            .push(pod);
    }

    let mut observations: Vec<DeploymentObservation> = Vec::new();
    for deployment in deployments {
        let name = deployment.metadata.name.clone();
        if name.is_empty() {
            continue;
        }
        let Some(containers) = deployment
            .spec
            .as_ref()
            .and_then(|spec| spec.template.as_ref())
            .and_then(|template| template.spec.as_ref())
            .map(|spec| spec.containers.clone())
        else {
            continue;
        };
        let empty: Vec<&PodWire> = Vec::new();
        let deployment_pods = pods_by_deployment.get(&name).unwrap_or(&empty);
        for container in &containers {
            let Some(desired_image) = container
                .image
                .clone()
                .filter(|image| !image.trim().is_empty())
            else {
                continue;
            };
            // digest -> (pod name, imageID verbatim) that resolved it.
            let mut resolved: std::collections::HashMap<ContentDigest, Vec<(String, String)>> =
                std::collections::HashMap::new();
            for pod in deployment_pods {
                let Some(status) = &pod.status else { continue };
                let Some(container_status) = status
                    .container_statuses
                    .iter()
                    .find(|status| status.name == container.name)
                else {
                    continue;
                };
                let Some(image_id) = &container_status.image_id else {
                    continue;
                };
                let Some(digest) = digest_from_image_id(image_id) else {
                    continue;
                };
                resolved.entry(digest).or_default().push((
                    pod.metadata.name.clone(),
                    image_id.clone(),
                ));
            }
            if resolved.len() != 1 {
                if resolved.len() > 1 {
                    warn!(
                        cluster,
                        namespace,
                        deployment = %name,
                        container = %container.name,
                        digests = resolved.len(),
                        "the pods of a deployment resolved more than one digest; nothing is accredited for this cycle"
                    );
                }
                continue;
            }
            let (digest, mut informants) = resolved.into_iter().next().expect("exactly one digest");
            informants.sort();
            informants.dedup();
            let pod_names: Vec<String> = informants.iter().map(|(pod, _)| pod.clone()).collect();
            let effective_image_id = informants[0].1.clone();
            let uid = deployment.metadata.uid.clone().unwrap_or_default();
            if uid.trim().is_empty() {
                warn!(
                    cluster,
                    namespace,
                    deployment = %name,
                    "a deployment without a uid accredits nothing this cycle"
                );
                continue;
            }
            let digest_provenance = provenance_for(&desired_image, &digest);
            let observation = DeploymentObservation {
                schema: DEPLOYMENT_OBSERVATION_SCHEMA.to_string(),
                cluster: cluster.to_string(),
                namespace: namespace.to_string(),
                kind: "Deployment".to_string(),
                name: name.clone(),
                uid,
                container: container.name.clone(),
                desired_image,
                effective_digest: digest.to_string(),
                effective_image_id,
                digest_provenance,
                pod_names,
                generation: deployment.metadata.generation,
                resource_version: deployment.metadata.resource_version.clone(),
                list_resource_version: list_resource_version.map(str::to_string),
                deployment_revision: deployment
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|map| map.get("deployment.kubernetes.io/revision"))
                    .cloned(),
                first_seen_at: now,
                last_seen_at: now,
                expires_at: now + chrono::Duration::from_std(ttl).unwrap_or_default(),
                owner: owner_facts(deployment),
                state: DeploymentObservationState::Observed,
            };
            match observation.validate() {
                Ok(()) => observations.push(observation),
                Err(error) => {
                    warn!(
                        cluster,
                        namespace,
                        deployment = %name,
                        container = %container.name,
                        %error,
                        "a mapped observation did not satisfy its contract; nothing is accredited for it"
                    );
                }
            }
        }
    }
    observations.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.container.cmp(&right.container))
    });
    observations
}

/// Where the collector's observations go. The production sink admits
/// them through the evidence pipeline behind the producer profile;
/// a test sink records them. Withdrawal is its own operation: admit
/// a `withdrawn` observation for the old claim, then withdraw its
/// support (see the module docs for the two steps).
#[async_trait]
pub trait DeploymentSink: Send + Sync {
    /// Admits one observation and returns the identity of the
    /// accepted record.
    async fn admit(&self, observation: &DeploymentObservation) -> Result<String, CollectorError>;

    /// Withdraws the claim a previous observation carried: no edge
    /// supported only by it remains asserted by this producer.
    async fn withdraw(&self, previous: &DeploymentObservation) -> Result<(), CollectorError>;
}

/// The collector's allowance, decided fail-closed: a principal the
/// deployment gave no profile, or a profile that does not admit
/// deployment observations, refuses before anything is ingested.
pub fn deployment_allowance(
    profiles: &AdmissionProfileRegistry,
    principal: &str,
) -> Result<AdmissionAllowance, CollectorError> {
    match profiles.decide(principal, &EvidenceType::DeploymentObservation) {
        ProfileDecision::Allowed(allowance) => Ok(allowance.clone()),
        ProfileDecision::Unconfigured | ProfileDecision::NotAllowed => {
            Err(CollectorError::RefusedProfile)
        }
    }
}

/// The content store of the evidence pipeline over the deployment's
/// blob store, as the receipt ingestor already does.
struct BlobBackedContent(Arc<dyn BlobStore>);

#[async_trait]
impl ContentStore for BlobBackedContent {
    async fn put(&self, content: Vec<u8>) -> Result<ContentDigest, StoreError> {
        self.0
            .put(&content)
            .await
            .map_err(|error| StoreError::Unavailable(error.to_string()))
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        match self.0.get(digest).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }

    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        match self.0.length(digest).await {
            Ok(length) => Ok(Some(length)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }
}

/// The production sink: admits deployment observations through the
/// evidence pipeline, as the receipt ingestor admits receipts — an
/// ephemeral in-process HMAC secret vouches for each delivery, and
/// the producer profile gate decides before anything is built.
pub struct DeploymentIngestor {
    evidence: Arc<dyn EvidenceStore>,
    /// `None` only where the ingestor was never wired to a graph
    /// (the fail-closed gate tests): the profile gate still decides
    /// first, and building the pipeline without a client refuses.
    client: Option<Arc<GraphClient>>,
    blob: Arc<dyn BlobStore>,
    profiles: AdmissionProfileRegistry,
    principal: String,
    account: String,
    region: String,
    ttl: Duration,
}

impl DeploymentIngestor {
    /// An ingestor over the evidence store, graph client and content
    /// store of the deployment, gated by `profiles` for `principal`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        evidence: Arc<DgraphEvidenceStore>,
        client: Arc<GraphClient>,
        blob: Arc<dyn BlobStore>,
        profiles: AdmissionProfileRegistry,
        principal: String,
        account: String,
        region: String,
        ttl: Duration,
    ) -> Self {
        Self {
            evidence,
            client: Some(client),
            blob,
            profiles,
            principal,
            account,
            region,
            ttl,
        }
    }

    async fn build_ingestion(
        &self,
    ) -> Result<(EvidenceIngestion, Arc<HmacEnvelopeAuthenticator>), CollectorError> {
        let client = self.client.clone().ok_or_else(|| {
            CollectorError::Store("the graph client is not wired".to_string())
        })?;
        let ledger = DgraphEventLedger::open(client, &self.account)
            .await
            .map_err(|error| CollectorError::Store(error.to_string()))?;
        let authenticator = Arc::new(HmacEnvelopeAuthenticator::new());
        let secret: [u8; 32] = rand::random();
        authenticator.register(
            DEPLOYMENT_COLLECTOR_PRODUCER_ID,
            ProducerCredentials {
                secret: secret.to_vec(),
                accounts: vec![self.account.clone()],
            },
        );
        Ok((
            EvidenceIngestion::new(
                Arc::new(BlobBackedContent(self.blob.clone())),
                self.evidence.clone(),
                Arc::new(ledger),
                authenticator.clone(),
            ),
            authenticator,
        ))
    }

    /// The envelope of one observation, with the verification and
    /// the accredited relation the profile fixes: the artifact of
    /// the effective digest (repository path without registry host)
    /// is `DeployedAs` the deployment identity.
    fn envelope_for(
        &self,
        observation: &DeploymentObservation,
        verification: &EvidenceVerification,
    ) -> Result<IngestionEnvelope, CollectorError> {
        let effective = observation
            .effective_digest_parsed()
            .ok_or_else(|| CollectorError::Invalid("the effective digest is not well formed".into()))?;
        let repository = image_repository_path(&observation.effective_image_id);
        let artifact =
            crate::trust::hrn::artifact_hrn(&self.region, &self.account, &repository, &effective);
        let deployment = Hrn::with_region(
            "hodei".to_string(),
            "artifacts".to_string(),
            self.region.clone(),
            self.account.clone(),
            "deployment".to_string(),
            format!(
                "{}/{}/Deployment/{}",
                observation.cluster, observation.namespace, observation.name
            ),
        );
        Ok(IngestionEnvelope {
            producer: Producer::new(
                DEPLOYMENT_COLLECTOR_PRODUCER_KIND,
                DEPLOYMENT_COLLECTOR_PRODUCER_ID,
            )
            .with_version(env!("CARGO_PKG_VERSION")),
            tenant_hrn: artifact.clone(),
            subject_refs: vec![artifact.clone(), deployment.clone()],
            evidence_type: EvidenceType::DeploymentObservation,
            schema_uri: Some(DEPLOYMENT_OBSERVATION_SCHEMA.to_string()),
            schema_version: Some(DEPLOYMENT_OBSERVATION_SCHEMA_VERSION.to_string()),
            source: SourceRef::by_external_id(observation.source_external_id()),
            content_digest: ContentDigest::of_bytes(&observation.canonical_bytes()),
            observed_at: observation.last_seen_at,
            valid_from: Some(observation.first_seen_at),
            valid_to: Some(observation.expires_at),
            verification: verification.clone(),
            normalization: Normalization::new(
                DEPLOYMENT_OBSERVATION_NORMALIZER,
                DEPLOYMENT_OBSERVATION_NORMALIZER_VERSION,
            ),
            correlation_id: None,
            relation_claim: Some(RelationClaim {
                relation: RelationType::DeployedAs,
                from: artifact,
                to: deployment,
                from_kind: NodeKind::Artifact,
                to_kind: NodeKind::Deployment,
            }),
            signature: String::new(),
        })
    }
}

#[async_trait]
impl DeploymentSink for DeploymentIngestor {
    async fn admit(
        &self,
        observation: &DeploymentObservation,
    ) -> Result<String, CollectorError> {
        // The profile gate decides BEFORE anything is built or sent:
        // a collector the deployment did not profile admits nothing.
        let allowance = deployment_allowance(&self.profiles, &self.principal)?;
        observation.validate()?;
        let mut envelope = self.envelope_for(observation, &allowance.verification)?;
        let (ingestion, authenticator) = self.build_ingestion().await?;
        envelope.signature = authenticator
            .sign(&envelope)
            .ok_or(CollectorError::RefusedProfile)?;
        let outcome = ingestion
            .ingest(IngestionRequest {
                envelope,
                content: observation.canonical_bytes(),
            })
            .await
            .map_err(|error| CollectorError::Store(error.to_string()))?;
        match outcome {
            IngestionOutcome::Accepted { evidence_id, .. }
            | IngestionOutcome::AlreadyAccepted { evidence_id }
            | IngestionOutcome::Revised { evidence_id, .. } => Ok(evidence_id.to_string()),
            IngestionOutcome::Rejected { .. } => Err(CollectorError::RefusedProfile),
        }
    }

    async fn withdraw(
        &self,
        previous: &DeploymentObservation,
    ) -> Result<(), CollectorError> {
        // Step 1: admit the withdrawal — a `withdrawn` observation
        // carrying the old claim, revising the previous record
        // through its (unchanged) external identity.
        let allowance = deployment_allowance(&self.profiles, &self.principal)?;
        let now = Utc::now();
        let mut withdrawn = previous.clone();
        withdrawn.state = DeploymentObservationState::Withdrawn;
        withdrawn.last_seen_at = now;
        withdrawn.expires_at = now + chrono::Duration::from_std(self.ttl).unwrap_or_default();
        if withdrawn.expires_at <= withdrawn.first_seen_at {
            withdrawn.first_seen_at = now;
        }
        withdrawn.validate()?;
        let mut envelope = self.envelope_for(&withdrawn, &allowance.verification)?;
        let (ingestion, authenticator) = self.build_ingestion().await?;
        envelope.signature = authenticator
            .sign(&envelope)
            .ok_or(CollectorError::RefusedProfile)?;
        let outcome = ingestion
            .ingest(IngestionRequest {
                envelope: envelope.clone(),
                content: withdrawn.canonical_bytes(),
            })
            .await
            .map_err(|error| CollectorError::Store(error.to_string()))?;
        let withdrawn_evidence_id = match outcome {
            IngestionOutcome::Accepted { evidence_id, .. }
            | IngestionOutcome::AlreadyAccepted { evidence_id }
            | IngestionOutcome::Revised { evidence_id, .. } => evidence_id,
            IngestionOutcome::Rejected { .. } => return Err(CollectorError::RefusedProfile),
        };
        // Step 2: withdraw the withdrawal's own support. The net is
        // a relation with no support from this producer, and the
        // history keeps both steps.
        ingestion
            .withdraw_support(&envelope, &withdrawn_evidence_id)
            .await
            .map_err(|error| CollectorError::Store(error.to_string()))?;
        Ok(())
    }
}

/// The identity a tracked deployment is remembered by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DeploymentKey {
    cluster: String,
    namespace: String,
    name: String,
    container: String,
}

impl DeploymentKey {
    fn of(observation: &DeploymentObservation) -> Self {
        Self {
            cluster: observation.cluster.clone(),
            namespace: observation.namespace.clone(),
            name: observation.name.clone(),
            container: observation.container.clone(),
        }
    }
}

/// What must change for a re-observation to be admitted again: the
/// timestamps alone never churn the evidence store.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MaterialFingerprint {
    effective_digest: String,
    desired_image: String,
    pod_names: Vec<String>,
    generation: Option<u64>,
    resource_version: Option<String>,
    deployment_revision: Option<String>,
    uid: String,
    owner: DeploymentOwner,
}

impl MaterialFingerprint {
    fn of(observation: &DeploymentObservation) -> Self {
        Self {
            effective_digest: observation.effective_digest.clone(),
            desired_image: observation.desired_image.clone(),
            pod_names: observation.pod_names.clone(),
            generation: observation.generation,
            resource_version: observation.resource_version.clone(),
            deployment_revision: observation.deployment_revision.clone(),
            uid: observation.uid.clone(),
            owner: observation.owner.clone(),
        }
    }
}

/// A deployment the collector has admitted and remembers, so it can
/// tell a continuation from a change and a disappearance from a
/// failed list.
#[derive(Debug, Clone)]
struct TrackedDeployment {
    observation: DeploymentObservation,
    evidence_id: String,
    fingerprint: MaterialFingerprint,
    /// The admitted fact's own expiry, frozen at admission. The
    /// tracked observation's expiry rolls forward in memory on
    /// every unchanged poll, so it cannot anchor the heartbeat
    /// calculation when the stored presence is missing (HSP-590):
    /// the fact's expiry — the last real confirmation — does.
    fact_expires_at: DateTime<Utc>,
}

/// One renewable presence confirmation: the deployment carrying
/// this external identity was confirmed still running at
/// `confirmed_at`, and that confirmation is asserted until
/// `expires_at`. It is presence only — it accredits no digest and
/// carries no observation content of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceRecord {
    /// The admitted evidence the confirmation renews.
    pub evidence_id: String,
    /// The observation's external identity it renews.
    pub external_id: String,
    /// When the collector last confirmed the deployment.
    pub confirmed_at: DateTime<Utc>,
    /// When this confirmation stops being asserted.
    pub expires_at: DateTime<Utc>,
}

/// The renewable presence of the admitted deployments (HSP-590):
/// the heartbeat store the collector writes and both durable views
/// read, shared in-process between them.
///
/// The admitted observation stays the immutable fact (what was
/// first seen, with which digest); presence separately says when it
/// was last confirmed and until when that confirmation is asserted.
/// Presence is keyed by the **admitted record's identity**
/// (`evidence_id`): two records that share an external identity —
/// two revisions, two tenants' claims over the same deployment —
/// keep independent presences, and clearing one claim's presence
/// never expires the other's. A heartbeat only ever moves a
/// confirmation forward: an older confirmation never overwrites a
/// newer one, and for the same record `expires_at` never decreases,
/// not even when a later confirmation carries an earlier expiry
/// (equal or non-monotonic clocks). A withdrawal clears its own
/// record's presence, so presence can extend a fact but never
/// resurrect a withdrawn or superseded claim.
#[derive(Debug, Default)]
pub struct DeploymentPresence {
    by_evidence: StdMutex<BTreeMap<String, PresenceRecord>>,
}

impl DeploymentPresence {
    /// An empty presence registry: every view falls back to the
    /// admitted fact's own validity.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores one confirmation for one admitted record, unless an
    /// older one is already kept for it: presence moves forward
    /// only, and for the same record `expires_at` is the maximum
    /// ever stored — a confirmation at the same instant, or a
    /// non-monotonic clock, can never move the expiry backwards.
    pub fn heartbeat(
        &self,
        evidence_id: &str,
        external_id: &str,
        confirmed_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) {
        let mut by_evidence = self
            .by_evidence
            .lock()
            .expect("the presence lock is not poisoned");
        match by_evidence.get(evidence_id) {
            Some(existing) if existing.confirmed_at > confirmed_at => {}
            Some(existing) => {
                let kept = PresenceRecord {
                    evidence_id: evidence_id.to_string(),
                    external_id: external_id.to_string(),
                    confirmed_at,
                    expires_at: existing.expires_at.max(expires_at),
                };
                by_evidence.insert(evidence_id.to_string(), kept);
            }
            None => {
                by_evidence.insert(
                    evidence_id.to_string(),
                    PresenceRecord {
                        evidence_id: evidence_id.to_string(),
                        external_id: external_id.to_string(),
                        confirmed_at,
                        expires_at,
                    },
                );
            }
        }
    }

    /// Drops the presence of one admitted record: a withdrawn
    /// deployment is not quietly resurrected by a stale
    /// confirmation, and no other record's presence is touched —
    /// not even another record carrying the same external identity.
    pub fn clear(&self, evidence_id: &str) {
        let mut by_evidence = self
            .by_evidence
            .lock()
            .expect("the presence lock is not poisoned");
        by_evidence.remove(evidence_id);
    }

    /// The kept confirmation of one admitted record, when any was
    /// stored for it.
    pub fn presence_of(&self, evidence_id: &str) -> Option<PresenceRecord> {
        self.by_evidence
            .lock()
            .expect("the presence lock is not poisoned")
            .get(evidence_id)
            .cloned()
    }

    /// The observation as the presence presents it: the immutable
    /// fact, with its last confirmation and expiry extended to the
    /// presence kept **for the record that admitted it**
    /// (`evidence_id`). Without that record's own presence — or
    /// when the kept presence speaks of another claim — the fact is
    /// returned unchanged; another record's presence, even under
    /// the same external identity, never extends it.
    pub fn extend_observation(
        &self,
        observation: &DeploymentObservation,
        evidence_id: &str,
    ) -> DeploymentObservation {
        let Some(presence) = self.presence_of(evidence_id) else {
            return observation.clone();
        };
        if presence.external_id != observation.source_external_id() {
            return observation.clone();
        }
        let mut extended = observation.clone();
        if presence.confirmed_at > extended.last_seen_at {
            extended.last_seen_at = presence.confirmed_at;
        }
        if presence.expires_at > extended.expires_at {
            extended.expires_at = presence.expires_at;
        }
        extended
    }

    /// The record as the presence presents it, for the graph view:
    /// a copy whose validity and observation instant are extended
    /// to the kept presence, or the record itself unchanged when no
    /// presence extends it. The admitted record is immutable and is
    /// never modified: this copies, so the store keeps the fact
    /// exactly as admitted. A record without a validity is never
    /// bounded by presence.
    pub fn extend_record(&self, record: &EvidenceRecord) -> EvidenceRecord {
        let Some(presence) = self.presence_of(record.id().as_str()) else {
            return record.clone();
        };
        if let Some(external_id) = record.source().external_id.as_deref()
            && presence.external_id != external_id
        {
            return record.clone();
        }
        let Some(valid_until) = record.valid_to() else {
            return record.clone();
        };
        if presence.expires_at <= valid_until && presence.confirmed_at <= record.observed_at() {
            return record.clone();
        }
        let mut builder = EvidenceRecord::builder(record.id().clone(), record.tenant_hrn().clone())
            .subjects(record.subject_refs().to_vec())
            .evidence_type(record.evidence_type().clone())
            .producer(record.producer().clone())
            .source(record.source().clone())
            .content(record.content().clone())
            .observed_at(record.observed_at().max(presence.confirmed_at))
            .verification(record.verification().clone())
            .normalization(record.normalization().clone())
            .recorded_at(record.recorded_at())
            .valid_to(valid_until.max(presence.expires_at));
        if let Some(valid_from) = record.valid_from() {
            builder = builder.valid_from(valid_from);
        }
        if let (Some(uri), Some(version)) = (record.schema_uri(), record.schema_version()) {
            builder = builder.schema(uri, version);
        }
        if let Some(scope) = record.inventory_scope() {
            builder = builder.inventory_scope(scope.clone());
        }
        if let Some(correlation_id) = record.correlation_id() {
            builder = builder.correlation_id(correlation_id);
        }
        builder.build()
    }
}

/// What one poll cycle did, in the open.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PollReport {
    /// Namespaces polled completely.
    pub namespaces_ok: usize,
    /// Namespaces whose poll failed (nothing admitted or withdrawn).
    pub namespaces_failed: usize,
    /// Observations admitted.
    pub admitted: usize,
    /// Observations skipped: materially unchanged since tracked.
    pub unchanged: usize,
    /// Presence heartbeats stored this cycle (HSP-590): bounded
    /// renewals of an unchanged deployment's confirmation — at
    /// most one per validity window in the nominal configuration,
    /// and never more than one per tracked deployment per poll.
    pub heartbeats: usize,
    /// Claims withdrawn (absence or digest change).
    pub withdrawn: usize,
}

/// The polling collector. It holds no store: admissions and
/// withdrawals go through its sink, and its memory only remembers
/// what it admitted itself.
pub struct DeploymentCollector {
    client: KubeClient,
    sink: Arc<dyn DeploymentSink>,
    cluster: String,
    namespaces: Vec<String>,
    ttl: Duration,
    poll_interval: Duration,
    presence: Arc<DeploymentPresence>,
    memory: Mutex<BTreeMap<DeploymentKey, TrackedDeployment>>,
}

impl DeploymentCollector {
    /// A collector over a Kubernetes client and a sink, scoped to
    /// the cluster and namespace allowlist of the configuration,
    /// keeping its presence (HSP-590) in a registry of its own.
    /// Production wiring shares one registry with the readers via
    /// [`Self::with_presence`].
    pub fn new(client: KubeClient, sink: Arc<dyn DeploymentSink>, config: &DeploymentsConfig) -> Self {
        Self::with_presence(
            client,
            sink,
            config,
            Arc::new(DeploymentPresence::new()),
        )
    }

    /// A collector whose presence heartbeats go to `presence`, the
    /// same registry the runtime-observations API and the graph
    /// freshness view read, so every view extends the admitted fact
    /// by the same confirmation.
    pub fn with_presence(
        client: KubeClient,
        sink: Arc<dyn DeploymentSink>,
        config: &DeploymentsConfig,
        presence: Arc<DeploymentPresence>,
    ) -> Self {
        Self {
            client,
            sink,
            cluster: config.cluster_id.clone(),
            namespaces: config.namespaces.clone(),
            ttl: Duration::from_secs(config.ttl_secs),
            poll_interval: Duration::from_secs(config.poll_interval_secs),
            presence,
            memory: Mutex::new(BTreeMap::new()),
        }
    }

    /// One poll of every allowlisted namespace. A namespace whose
    /// lists cannot be read complete admits and withdraws nothing
    /// this cycle; the failure is reported, never hidden.
    pub async fn poll_once(&self, now: DateTime<Utc>) -> PollReport {
        let mut report = PollReport::default();
        for namespace in &self.namespaces {
            match self.poll_namespace(namespace, now).await {
                Ok(outcome) => {
                    report.namespaces_ok += 1;
                    report.admitted += outcome.admitted;
                    report.unchanged += outcome.unchanged;
                    report.heartbeats += outcome.heartbeats;
                    report.withdrawn += outcome.withdrawn;
                }
                Err(error) => {
                    report.namespaces_failed += 1;
                    warn!(
                        namespace,
                        %error,
                        "the deployment poll of a namespace failed; nothing was admitted or withdrawn from it this cycle"
                    );
                }
            }
        }
        report
    }

    async fn poll_namespace(
        &self,
        namespace: &str,
        now: DateTime<Utc>,
    ) -> Result<PollReport, CollectorError> {
        // Atomicity: the three lists are read complete BEFORE
        // anything is admitted or withdrawn. A failure here returns
        // before a single sink call.
        let (deployments, list_resource_version) = self
            .client
            .list_all::<DeploymentWire>(&format!(
                "/apis/apps/v1/namespaces/{namespace}/deployments"
            ))
            .await?;
        let (replicasets, _) = self
            .client
            .list_all::<ReplicaSetWire>(&format!(
                "/apis/apps/v1/namespaces/{namespace}/replicasets"
            ))
            .await?;
        let (pods, _) = self
            .client
            .list_all::<PodWire>(&format!("/api/v1/namespaces/{namespace}/pods"))
            .await?;
        let observed = map_namespace(
            &self.cluster,
            namespace,
            &deployments,
            &replicasets,
            &pods,
            list_resource_version.as_deref(),
            now,
            self.ttl,
        );

        let mut outcome = PollReport::default();
        let mut memory = self.memory.lock().await;
        let mut observed_keys: BTreeSet<DeploymentKey> = BTreeSet::new();
        for mut observation in observed {
            let key = DeploymentKey::of(&observation);
            observed_keys.insert(key.clone());
            let previous = memory.get(&key).cloned();
            if let Some(previous) = &previous {
                let same_digest =
                    previous.observation.effective_digest == observation.effective_digest;
                if same_digest
                    && previous.fingerprint == MaterialFingerprint::of(&observation)
                {
                    // Bounded heartbeat (HSP-590): the admitted fact
                    // is conserved — no new content evidence for an
                    // unchanged deployment — but its renewable
                    // presence is stored before the current validity
                    // runs out: when the next scheduled poll would
                    // land at or after the expiry of the last stored
                    // confirmation, by the shared rule. The tracked
                    // observation's own expiry rolls forward every
                    // poll in memory, so it cannot judge this: the
                    // stored presence (seeded by the admission) is
                    // the confirmation both views present. At most
                    // one heartbeat per validity window, never one
                    // per poll, and only on a complete successful
                    // listing like this one.
                    // When the stored presence is missing (lost
                    // while this memory survives), the anchor is
                    // the admitted fact's own expiry — never the
                    // tracked observation's, which rolls forward on
                    // every poll and would never come due.
                    let confirmed_expires = self
                        .presence
                        .presence_of(&previous.evidence_id)
                        .map(|kept| kept.expires_at)
                        .unwrap_or(previous.fact_expires_at);
                    let renew_before = confirmed_expires
                        - chrono::Duration::from_std(self.poll_interval).unwrap_or_default();
                    let heartbeat_due = validity_expired(renew_before, now);
                    let renewed_expires = now
                        + chrono::Duration::from_std(self.ttl).unwrap_or_default();
                    if let Some(tracked) = memory.get_mut(&key) {
                        debug!(
                            evidence_id = %tracked.evidence_id,
                            deployment = %key.name,
                            container = %key.container,
                            "the tracked deployment is unchanged; only its freshness moved"
                        );
                        tracked.observation.last_seen_at = now;
                        tracked.observation.expires_at = renewed_expires;
                    }
                    if heartbeat_due {
                        self.presence.heartbeat(
                            &previous.evidence_id,
                            &previous.observation.source_external_id(),
                            now,
                            renewed_expires,
                        );
                        outcome.heartbeats += 1;
                    }
                    outcome.unchanged += 1;
                    continue;
                }
                observation.first_seen_at = if same_digest {
                    previous.observation.first_seen_at
                } else {
                    now
                };
                if !same_digest {
                    // The digest changed: withdraw the old claim
                    // before admitting the new one, and drop its
                    // presence so no stale confirmation outlives it.
                    self.sink.withdraw(&previous.observation).await?;
                    self.presence.clear(&previous.evidence_id);
                    memory.remove(&key);
                    outcome.withdrawn += 1;
                }
            }
            let evidence_id = self.sink.admit(&observation).await?;
            // The admission itself is the first confirmation of the
            // new fact's presence; both views extend the fact by it.
            self.presence.heartbeat(
                &evidence_id,
                &observation.source_external_id(),
                now,
                observation.expires_at,
            );
            memory.insert(
                key,
                TrackedDeployment {
                    fingerprint: MaterialFingerprint::of(&observation),
                    fact_expires_at: observation.expires_at,
                    observation,
                    evidence_id,
                },
            );
            outcome.admitted += 1;
        }
        // Withdrawals by absence — reachable only with complete
        // lists, so an absent deployment is an observed absence.
        let stale: Vec<DeploymentKey> = memory
            .keys()
            .filter(|key| key.namespace == namespace && !observed_keys.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            let previous = memory.remove(&key).expect("a key just listed");
            self.sink.withdraw(&previous.observation).await?;
            self.presence.clear(&previous.evidence_id);
            outcome.withdrawn += 1;
        }
        Ok(outcome)
    }
}

/// Spawns the collector loop, style of the quota reconciler: tick,
/// poll, warn on failure without taking the service down.
pub fn spawn_deployment_collector(collector: DeploymentCollector, poll_interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(poll_interval);
        loop {
            ticker.tick().await;
            let report = collector.poll_once(Utc::now()).await;
            if report.namespaces_failed > 0 {
                warn!(
                    namespaces_failed = report.namespaces_failed,
                    "the deployment collector poll failed for a namespace; its inventory is stale"
                );
            } else if report.admitted > 0 || report.withdrawn > 0 {
                info!(
                    admitted = report.admitted,
                    unchanged = report.unchanged,
                    heartbeats = report.heartbeats,
                    withdrawn = report.withdrawn,
                    "the deployment collector updated the inventory"
                );
            } else {
                debug!(
                    unchanged = report.unchanged,
                    "the deployment collector poll found no change"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hodei_evidence::{DigestProvenance, EvidenceId, EvidenceRecord};
    use hodei_evidence::application::admission_profile::{AdmissionAllowance, ProducerProfile};
    use hodei_hub::blob::FileBlobStore;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn hex64(character: char) -> String {
        character.to_string().repeat(64)
    }

    fn moment(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_767_322_800 + secs, 0)
            .single()
            .expect("a moment")
    }

    fn deployment_value(name: &str, container: &str, image: &str) -> serde_json::Value {
        json!({
            "metadata": {
                "name": name, "namespace": "apps", "uid": format!("uid-{name}"),
                "generation": 2, "resourceVersion": "100",
                "labels": {"app.kubernetes.io/name": name},
                "annotations": {"deployment.kubernetes.io/revision": "5"}
            },
            "spec": {"template": {"metadata": {"labels": {}},
                "spec": {"containers": [{"name": container, "image": image}]}}}
        })
    }

    fn replicaset_value(name: &str, deployment: &str) -> serde_json::Value {
        json!({
            "metadata": {"name": name, "namespace": "apps",
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment",
                    "name": deployment, "controller": true}]}
        })
    }

    fn pod_value(
        name: &str,
        replicaset: &str,
        container: &str,
        image: &str,
        image_id: &str,
    ) -> serde_json::Value {
        json!({
            "metadata": {"name": name, "namespace": "apps",
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "name": replicaset, "controller": true}]},
            "spec": {"containers": [{"name": container, "image": image}]},
            "status": {"containerStatuses": [{"name": container, "image": image, "imageID": image_id}]}
        })
    }

    fn list_body(items: Vec<serde_json::Value>, continuation: Option<&str>) -> String {
        let mut metadata = json!({"resourceVersion": "100"});
        if let Some(token) = continuation {
            metadata["continue"] = json!(token);
        }
        json!({"metadata": metadata, "items": items}).to_string()
    }

    fn wire<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).expect("the fixture deserializes")
    }

    #[test]
    fn the_mapper_resolves_the_digest_from_the_running_pod_only() {
        // The status `image` decoy carries yet another digest: the
        // config digest. Only the imageID may be accredited.
        let deployment = wire::<DeploymentWire>(deployment_value(
            "web",
            "web",
            "docker.io/library/web:v1",
        ));
        let replicaset = wire::<ReplicaSetWire>(replicaset_value("web-abc", "web"));
        let pod = wire::<PodWire>(pod_value(
            "web-abc-xyz",
            "web-abc",
            "web",
            &format!("docker.io/library/web@sha256:{}", hex64('c')),
            &format!("docker.io/library/web@sha256:{}", hex64('a')),
        ));
        let mapped = map_namespace(
            "lab",
            "apps",
            &[deployment],
            &[replicaset],
            &[pod],
            Some("100"),
            moment(0),
            Duration::from_secs(300),
        );
        assert_eq!(mapped.len(), 1);
        let observation = &mapped[0];
        assert_eq!(observation.effective_digest, format!("sha256:{}", hex64('a')));
        assert_eq!(observation.desired_image, "docker.io/library/web:v1");
        assert_eq!(
            observation.digest_provenance,
            DigestProvenance::ResolvedByRunningPod
        );
        assert_eq!(observation.pod_names, vec!["web-abc-xyz".to_string()]);
        assert_eq!(observation.deployment_revision.as_deref(), Some("5"));
        assert_eq!(
            observation.owner.app_name.as_deref(),
            Some("web"),
            "the owner facts come from the deployment labels"
        );
    }

    #[test]
    fn a_spec_pin_that_disagrees_with_the_running_pod_accredits_nothing() {
        // Mutant guard (a): accrediting from spec.image instead of
        // imageID would report the 'b' digest pinned-in-spec here.
        let deployment = wire::<DeploymentWire>(deployment_value(
            "web",
            "web",
            &format!("127.0.0.1:32000/apps/web@sha256:{}", hex64('b')),
        ));
        let replicaset = wire::<ReplicaSetWire>(replicaset_value("web-abc", "web"));
        let pod = wire::<PodWire>(pod_value(
            "web-abc-xyz",
            "web-abc",
            "web",
            "127.0.0.1:32000/apps/web:v1",
            &format!("127.0.0.1:32000/apps/web@sha256:{}", hex64('a')),
        ));
        let mapped = map_namespace(
            "lab",
            "apps",
            &[deployment],
            &[replicaset],
            &[pod],
            None,
            moment(0),
            Duration::from_secs(300),
        );
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].effective_digest, format!("sha256:{}", hex64('a')));
        assert_eq!(
            mapped[0].digest_provenance,
            DigestProvenance::ResolvedByRunningPod
        );
    }

    #[test]
    fn a_coinciding_spec_pin_is_pinned_in_spec() {
        let image = format!("127.0.0.1:32000/apps/web@sha256:{}", hex64('a'));
        let deployment = wire::<DeploymentWire>(deployment_value("web", "web", &image));
        let replicaset = wire::<ReplicaSetWire>(replicaset_value("web-abc", "web"));
        let pod = wire::<PodWire>(pod_value(
            "web-abc-xyz",
            "web-abc",
            "web",
            &image,
            &image,
        ));
        let mapped = map_namespace(
            "lab",
            "apps",
            &[deployment],
            &[replicaset],
            &[pod],
            None,
            moment(0),
            Duration::from_secs(300),
        );
        assert_eq!(mapped.len(), 1);
        assert_eq!(
            mapped[0].digest_provenance,
            DigestProvenance::PinnedInSpec
        );
    }

    #[test]
    fn the_repository_path_drops_the_registry_host_including_ports() {
        assert_eq!(
            image_repository_path(&format!(
                "127.0.0.1:32000/fabric-dev/controller@sha256:{}",
                hex64('e')
            )),
            "fabric-dev/controller"
        );
        assert_eq!(
            image_repository_path(&format!("docker.io/library/web@sha256:{}", hex64('a'))),
            "library/web"
        );
        assert_eq!(
            image_repository_path(&format!("traefik/whoami@sha256:{}", hex64('a'))),
            "traefik/whoami"
        );
    }

    /// A loopback stub of the Kubernetes list API: canned answers by
    /// path substring, mutable between polls.
    struct StubServer {
        base: String,
        routes: Arc<Mutex<Vec<(String, u16, String)>>>,
    }

    impl StubServer {
        async fn start(routes: Vec<(String, u16, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the stub");
            let address = listener.local_addr().expect("the stub address");
            let routes = Arc::new(Mutex::new(routes));
            let served = routes.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let routes = served.clone();
                    tokio::spawn(async move {
                        let mut buffer = vec![0u8; 8192];
                        let read = socket.read(&mut buffer).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                        let path = request
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let (status, body) = {
                            let routes = routes.lock().await;
                            routes
                                .iter()
                                .find(|(needle, _, _)| path.contains(needle.as_str()))
                                .map(|(_, status, body)| (*status, body.clone()))
                                .unwrap_or((404, "{}".to_string()))
                        };
                        let reason = if status == 200 { "OK" } else { "Error" };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                base: format!("http://{address}"),
                routes,
            }
        }

        async fn set(&self, needle: &str, status: u16, body: String) {
            let mut routes = self.routes.lock().await;
            if let Some(route) = routes.iter_mut().find(|(key, _, _)| key == needle) {
                route.1 = status;
                route.2 = body;
            }
        }
    }

    #[derive(Default)]
    struct FakeSink {
        admitted: Mutex<Vec<DeploymentObservation>>,
        withdrawn: Mutex<Vec<DeploymentObservation>>,
    }

    #[async_trait]
    impl DeploymentSink for FakeSink {
        async fn admit(
            &self,
            observation: &DeploymentObservation,
        ) -> Result<String, CollectorError> {
            let mut admitted = self.admitted.lock().await;
            admitted.push(observation.clone());
            Ok(format!("evd-fake-{}", admitted.len()))
        }

        async fn withdraw(
            &self,
            previous: &DeploymentObservation,
        ) -> Result<(), CollectorError> {
            self.withdrawn.lock().await.push(previous.clone());
            Ok(())
        }
    }

    fn test_config() -> DeploymentsConfig {
        DeploymentsConfig {
            enabled: true,
            account: "acme".to_string(),
            region: "eu-west-1".to_string(),
            cluster_id: "lab".to_string(),
            namespaces: vec!["apps".to_string()],
            principal: String::new(),
            kubeconfig: None,
            kubeconfig_context: None,
            sa_token_path: None,
            poll_interval_secs: 60,
            ttl_secs: 300,
        }
    }

    fn collector_for(stub: &StubServer, sink: Arc<FakeSink>) -> DeploymentCollector {
        let client = KubeClient::new(KubeConnection {
            server: stub.base.clone(),
            token: "test-token".to_string(),
            ca_pem: None,
        })
        .expect("the stub client builds");
        DeploymentCollector::new(client, sink, &test_config())
    }

    fn collector_with_presence(
        stub: &StubServer,
        sink: Arc<FakeSink>,
        presence: Arc<DeploymentPresence>,
    ) -> DeploymentCollector {
        let client = KubeClient::new(KubeConnection {
            server: stub.base.clone(),
            token: "test-token".to_string(),
            ca_pem: None,
        })
        .expect("the stub client builds");
        DeploymentCollector::with_presence(client, sink, &test_config(), presence)
    }

    fn happy_routes() -> Vec<(String, u16, String)> {
        vec![
            (
                "/deployments".to_string(),
                200,
                list_body(
                    vec![deployment_value("web", "web", "docker.io/library/web:v1")],
                    None,
                ),
            ),
            (
                "/replicasets".to_string(),
                200,
                list_body(vec![replicaset_value("web-abc", "web")], None),
            ),
            (
                "/pods".to_string(),
                200,
                list_body(
                    vec![pod_value(
                        "web-abc-xyz",
                        "web-abc",
                        "web",
                        "docker.io/library/web:v1",
                        &format!("docker.io/library/web@sha256:{}", hex64('a')),
                    )],
                    None,
                ),
            ),
        ]
    }

    #[tokio::test]
    async fn a_poll_admits_once_then_skips_the_unchanged_then_withdraws_on_absence() {
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let collector = collector_for(&stub, sink.clone());

        let first = collector.poll_once(moment(0)).await;
        assert_eq!(first.admitted, 1);
        assert_eq!(sink.admitted.lock().await.len(), 1);

        let second = collector.poll_once(moment(60)).await;
        assert_eq!(second.admitted, 0);
        assert_eq!(second.unchanged, 1, "timestamps alone do not churn evidence");
        assert_eq!(sink.admitted.lock().await.len(), 1);

        // The deployment is absent from a complete listing: withdrawal.
        stub.set("/deployments", 200, list_body(vec![], None)).await;
        let third = collector.poll_once(moment(120)).await;
        assert_eq!(third.withdrawn, 1);
        assert_eq!(sink.withdrawn.lock().await.len(), 1);
        assert_eq!(
            sink.withdrawn.lock().await[0].name, "web",
            "the withdrawn claim is the one that was admitted"
        );
    }

    #[tokio::test]
    async fn a_stable_deployment_stays_valid_at_360_with_one_bounded_heartbeat() {
        // AC1 + AC3 (HSP-590): virtual clock, TTL 300s, polls every
        // 60s over the same deployment. On the base revision this
        // failed with the single admitted fact expiring at t=300
        // while the deployment stayed observed: unchanged polls
        // renewed only the collector's memory. Now the first
        // observation is conserved as the fact and one bounded
        // presence heartbeat (stored at t=240, one poll before
        // expiry) keeps both views valid at t=360 — with no new
        // content evidence per pulse (7 polls, 1 admission, 1
        // heartbeat).
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let presence = Arc::new(DeploymentPresence::new());
        let collector = collector_with_presence(&stub, sink.clone(), presence.clone());

        let mut admitted = 0;
        let mut heartbeats = 0;
        for secs in [0, 60, 120, 180, 240, 300, 360] {
            let report = collector.poll_once(moment(secs)).await;
            admitted += report.admitted;
            heartbeats += report.heartbeats;
        }
        assert_eq!(admitted, 1, "writes measured: one content admission");
        assert_eq!(heartbeats, 1, "writes measured: one bounded heartbeat");
        assert_eq!(sink.admitted.lock().await.len(), 1);
        assert_eq!(sink.withdrawn.lock().await.len(), 0);

        let fact = sink.admitted.lock().await[0].clone();
        assert_eq!(fact.first_seen_at, moment(0), "the first observation is conserved");
        assert_eq!(fact.expires_at, moment(300), "the admitted fact is immutable");
        let kept = presence
            .presence_of("evd-fake-1")
            .expect("the heartbeat was stored");
        assert_eq!(kept.confirmed_at, moment(240));
        assert_eq!(kept.expires_at, moment(540));

        let view = presence.extend_observation(&fact, "evd-fake-1");
        assert_eq!(view.first_seen_at, moment(0));
        assert_eq!(view.last_seen_at, moment(240));
        assert_eq!(view.expires_at, moment(540));
        assert!(
            !validity_expired(view.expires_at, moment(360)),
            "still valid at t=360 under the shared rule"
        );
    }

    #[tokio::test]
    async fn failed_polls_never_heartbeat_so_both_views_expire_at_last_heartbeat() {
        // AC2 failure (HSP-590): once polls fail, no heartbeat is
        // stored, presence keeps the last confirmation, and both
        // views (extended observation and extended record valid_to)
        // expire at that same instant under the shared rule.
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let presence = Arc::new(DeploymentPresence::new());
        let collector = collector_with_presence(&stub, sink.clone(), presence.clone());
        for secs in [0, 60, 120, 180, 240] {
            collector.poll_once(moment(secs)).await;
        }

        stub.set("/pods", 500, "{}".to_string()).await;
        for secs in [300, 360, 420, 480] {
            let report = collector.poll_once(moment(secs)).await;
            assert_eq!(report.namespaces_failed, 1);
            assert_eq!(report.heartbeats, 0, "a failed poll confirms nothing");
            assert_eq!(report.admitted, 0);
            assert_eq!(report.withdrawn, 0);
        }

        let fact = sink.admitted.lock().await[0].clone();
        let kept = presence
            .presence_of("evd-fake-1")
            .expect("the last successful heartbeat is kept");
        assert_eq!(kept.confirmed_at, moment(240), "no confirmation after the failure");
        let view = presence.extend_observation(&fact, "evd-fake-1");
        assert_eq!(view.expires_at, moment(540));
        assert!(!validity_expired(view.expires_at, moment(539)));
        assert!(
            validity_expired(view.expires_at, moment(540)),
            "observation view expired at the presence instant"
        );
    }

    #[tokio::test]
    async fn absence_withdraws_and_clears_presence() {
        // AC2 absence (HSP-590): a complete listing without the
        // deployment withdraws the claim and clears its presence,
        // so no stale confirmation keeps it visible.
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let presence = Arc::new(DeploymentPresence::new());
        let collector = collector_with_presence(&stub, sink.clone(), presence.clone());
        collector.poll_once(moment(0)).await;
        collector.poll_once(moment(60)).await;
        let fact = sink.admitted.lock().await[0].clone();
        assert!(presence.presence_of("evd-fake-1").is_some());

        stub.set("/deployments", 200, list_body(vec![], None)).await;
        let report = collector.poll_once(moment(120)).await;
        assert_eq!(report.withdrawn, 1);
        assert!(
            presence.presence_of("evd-fake-1").is_none(),
            "the withdrawn claim keeps no presence"
        );
        let view = presence.extend_observation(&fact, "evd-fake-1");
        assert_eq!(view, fact, "without presence the view is the fact itself");
        assert!(validity_expired(view.expires_at, moment(360)));
    }

    #[tokio::test]
    async fn a_restart_without_confirmations_falls_back_to_the_fact_expiry_in_both_views() {
        // AC2 restart (HSP-590): presence is process-local. A
        // restarted collector (fresh registry) that confirms
        // nothing leaves both views on the admitted fact's expiry
        // — the same instant in the observation and the record —
        // until its next poll re-confirms presence.
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let presence_before = Arc::new(DeploymentPresence::new());
        let collector_before =
            collector_with_presence(&stub, sink.clone(), presence_before.clone());
        for secs in [0, 60, 120, 180, 240] {
            collector_before.poll_once(moment(secs)).await;
        }
        let fact = sink.admitted.lock().await[0].clone();
        assert_eq!(
            presence_before
                .presence_of("evd-fake-1")
                .expect("heartbeat before the restart")
                .expires_at,
            moment(540)
        );

        // The restart: a fresh registry, as a new process would have.
        let presence_after = Arc::new(DeploymentPresence::new());
        assert!(presence_after.presence_of("evd-fake-1").is_none());
        let view = presence_after.extend_observation(&fact, "evd-fake-1");
        assert_eq!(view.expires_at, moment(300));
        assert!(!validity_expired(view.expires_at, moment(299)));
        assert!(
            validity_expired(view.expires_at, moment(300)),
            "both views fall back to the fact expiry instant"
        );

        // The restarted collector re-confirms on its next poll: a
        // new admission (the pre-existing restart behaviour) stores
        // fresh presence grounded in the re-observation.
        let collector_after =
            collector_with_presence(&stub, sink.clone(), presence_after.clone());
        let report = collector_after.poll_once(moment(360)).await;
        assert_eq!(report.admitted, 1);
        assert_eq!(
            presence_after
                .presence_of("evd-fake-2")
                .expect("presence re-established after the restart")
                .expires_at,
            moment(660)
        );
    }

    #[test]
    fn presence_extends_a_record_copy_without_touching_the_admitted_record() {
        // The graph-side extension (HSP-590): the record the
        // freshness dimension judges is a copy extended by
        // presence; the admitted record itself never moves.
        use hodei_evidence::domain::content::ContentRef;
        use hodei_evidence::domain::evidence::{EvidenceVerification, Producer, SourceRef};
        let presence = DeploymentPresence::new();
        presence.heartbeat("evd-1", "ext-1", moment(240), moment(540));
        // An older confirmation never overwrites a newer one.
        presence.heartbeat("evd-1", "ext-1", moment(180), moment(480));
        assert_eq!(
            presence.presence_of("evd-1").expect("kept").expires_at,
            moment(540)
        );

        let tenant = Hrn::from_string("hrn:hodei:artifacts:eu:acme:artifact/repo/sha256-abc")
            .expect("a tenant hrn");
        let record = EvidenceRecord::builder(EvidenceId::new("evd-1".to_string()), tenant)
            .producer(Producer::new("connector", "k8s-deployment-collector"))
            .source(SourceRef::by_external_id("ext-1"))
            .content(ContentRef::by_digest(hodei_evidence::ContentDigest::of_bytes(
                b"fact bytes",
            )))
            .observed_at(moment(0))
            .valid_to(moment(300))
            .verification(EvidenceVerification::unverified())
            .build();

        let extended = presence.extend_record(&record);
        assert_eq!(record.valid_to(), Some(moment(300)), "the admitted record is immutable");
        assert_eq!(extended.valid_to(), Some(moment(540)));
        assert_eq!(extended.observed_at(), moment(240));
        assert_eq!(extended.id(), record.id());
        assert_eq!(extended.content(), record.content());
        assert!(
            !validity_expired(extended.valid_to().expect("extended"), moment(360)),
            "graph view still valid at t=360, like the API view"
        );
        assert!(validity_expired(
            extended.valid_to().expect("extended"),
            moment(540)
        ));
    }

    #[test]
    fn two_records_sharing_an_external_id_keep_independent_presence() {
        // Amendment A (HSP-590): presence is keyed by the admitted
        // record's identity. Two records under one external identity
        // (two revisions, two tenants over one deployment) extend
        // only from their own confirmation, and clearing one never
        // expires the other.
        use hodei_evidence::domain::content::ContentRef;
        use hodei_evidence::domain::evidence::{EvidenceVerification, Producer, SourceRef};
        let presence = DeploymentPresence::new();
        presence.heartbeat("evd-1", "ext-shared", moment(240), moment(540));
        presence.heartbeat("evd-2", "ext-shared", moment(60), moment(360));

        let tenant = Hrn::from_string("hrn:hodei:artifacts:eu:acme:artifact/repo/sha256-abc")
            .expect("a tenant hrn");
        let record_of = |id: &str| {
            EvidenceRecord::builder(EvidenceId::new(id.to_string()), tenant.clone())
                .producer(Producer::new("connector", "k8s-deployment-collector"))
                .source(SourceRef::by_external_id("ext-shared"))
                .content(ContentRef::by_digest(hodei_evidence::ContentDigest::of_bytes(
                    b"fact bytes",
                )))
                .observed_at(moment(0))
                .valid_to(moment(300))
                .verification(EvidenceVerification::unverified())
                .build()
        };

        assert_eq!(
            presence.extend_record(&record_of("evd-1")).valid_to(),
            Some(moment(540)),
            "evd-1 extends from its own heartbeat"
        );
        assert_eq!(
            presence.extend_record(&record_of("evd-2")).valid_to(),
            Some(moment(360)),
            "evd-2 extends from its own, not from evd-1's"
        );

        presence.clear("evd-1");
        assert!(presence.presence_of("evd-1").is_none());
        let kept = presence
            .presence_of("evd-2")
            .expect("clearing evd-1 must not expire evd-2's presence");
        assert_eq!(kept.confirmed_at, moment(60));
        assert_eq!(kept.expires_at, moment(360));
        assert_eq!(
            presence.extend_record(&record_of("evd-1")).valid_to(),
            Some(moment(300)),
            "the cleared record falls back to its own fact validity"
        );
        assert_eq!(
            presence.extend_record(&record_of("evd-2")).valid_to(),
            Some(moment(360)),
            "the surviving record is still extended by its presence"
        );
    }

    #[test]
    fn a_heartbeat_never_moves_the_expiry_backwards_for_the_same_record() {
        // Amendment B (HSP-590): with an equal confirmation instant
        // the stored expiry is the maximum ever seen for the
        // record, and a newer confirmation carrying an earlier
        // expiry (non-monotonic clock) cannot shrink it either —
        // while an older confirmation is ignored entirely.
        let presence = DeploymentPresence::new();
        presence.heartbeat("evd-1", "ext-1", moment(240), moment(540));
        presence.heartbeat("evd-1", "ext-1", moment(240), moment(480));
        let kept = presence.presence_of("evd-1").expect("kept");
        assert_eq!(kept.confirmed_at, moment(240));
        assert_eq!(kept.expires_at, moment(540), "equal instant: expiry never regresses");

        presence.heartbeat("evd-1", "ext-1", moment(300), moment(500));
        let kept = presence.presence_of("evd-1").expect("kept");
        assert_eq!(kept.confirmed_at, moment(300));
        assert_eq!(kept.expires_at, moment(540), "newer confirmation, earlier expiry: max wins");

        presence.heartbeat("evd-1", "ext-1", moment(200), moment(900));
        let kept = presence.presence_of("evd-1").expect("kept");
        assert_eq!(kept.confirmed_at, moment(300), "an older confirmation is ignored");
        assert_eq!(kept.expires_at, moment(540));
    }

    #[tokio::test]
    async fn lost_presence_with_live_memory_reheartbeats_against_the_fact_expiry() {
        // Amendment C (HSP-590): the collector memory survives but
        // the stored presence is gone. The heartbeat calculation
        // anchors on the admitted fact's expiry (300), not on the
        // tracked observation's rolling in-memory expiry — which
        // the unchanged polls keep pushing forward and against
        // which no heartbeat would ever come due. The next
        // successful poll at the fact's due point (t=240, one poll
        // before the fact expires) heartbeats again and extends
        // the views well past the fact's expiry.
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let presence = Arc::new(DeploymentPresence::new());
        let collector = collector_with_presence(&stub, sink.clone(), presence.clone());
        for secs in [0, 60, 120, 180] {
            let report = collector.poll_once(moment(secs)).await;
            assert_eq!(report.heartbeats, 0, "no heartbeat due yet at t={secs}");
        }
        assert!(presence.presence_of("evd-fake-1").is_some());

        presence.clear("evd-fake-1");
        assert!(presence.presence_of("evd-fake-1").is_none());

        let report = collector.poll_once(moment(240)).await;
        assert_eq!(report.unchanged, 1);
        assert_eq!(
            report.heartbeats, 1,
            "presence re-stored against the fact's expiry, before it runs out"
        );
        assert_eq!(sink.admitted.lock().await.len(), 1, "no new content evidence");
        let fact = sink.admitted.lock().await[0].clone();
        assert_eq!(fact.expires_at, moment(300), "the admitted fact is untouched");
        let view = presence.extend_observation(&fact, "evd-fake-1");
        assert_eq!(view.expires_at, moment(540));
        assert!(!validity_expired(view.expires_at, moment(360)));
    }

    #[tokio::test]
    async fn a_failed_list_admits_and_withdraws_nothing() {
        // Mutant guard (b): withdrawing on a partial or failed list
        // would withdraw here, while the pods list is failing.
        let stub = StubServer::start(happy_routes()).await;
        let sink = Arc::new(FakeSink::default());
        let collector = collector_for(&stub, sink.clone());
        assert_eq!(collector.poll_once(moment(0)).await.admitted, 1);

        stub.set("/pods", 500, "{}".to_string()).await;
        let failed = collector.poll_once(moment(60)).await;
        assert_eq!(failed.namespaces_failed, 1);
        assert_eq!(failed.admitted, 0);
        assert_eq!(failed.withdrawn, 0);
        assert_eq!(sink.admitted.lock().await.len(), 1);
        assert_eq!(
            sink.withdrawn.lock().await.len(),
            0,
            "a failed list is not an absence"
        );

        // The tracked deployment survived the failed cycle: once the
        // lists read complete again, its absence withdraws it.
        stub.set(
            "/pods",
            200,
            list_body(
                vec![pod_value(
                    "web-abc-xyz",
                    "web-abc",
                    "web",
                    "docker.io/library/web:v1",
                    &format!("docker.io/library/web@sha256:{}", hex64('a')),
                )],
                None,
            ),
        )
        .await;
        stub.set("/deployments", 200, list_body(vec![], None)).await;
        let recovered = collector.poll_once(moment(120)).await;
        assert_eq!(recovered.withdrawn, 1);
    }

    #[tokio::test]
    async fn pagination_follows_continue_tokens() {
        let routes = vec![
            (
                "continue=tok2".to_string(),
                200,
                list_body(
                    vec![deployment_value("api", "api", "docker.io/library/api:v2")],
                    None,
                ),
            ),
            (
                "/deployments".to_string(),
                200,
                list_body(
                    vec![deployment_value("web", "web", "docker.io/library/web:v1")],
                    Some("tok2"),
                ),
            ),
            (
                "/replicasets".to_string(),
                200,
                list_body(
                    vec![
                        replicaset_value("web-abc", "web"),
                        replicaset_value("api-def", "api"),
                    ],
                    None,
                ),
            ),
            (
                "/pods".to_string(),
                200,
                list_body(
                    vec![
                        pod_value(
                            "web-abc-xyz",
                            "web-abc",
                            "web",
                            "docker.io/library/web:v1",
                            &format!("docker.io/library/web@sha256:{}", hex64('a')),
                        ),
                        pod_value(
                            "api-def-xyz",
                            "api-def",
                            "api",
                            "docker.io/library/api:v2",
                            &format!("docker.io/library/api@sha256:{}", hex64('b')),
                        ),
                    ],
                    None,
                ),
            ),
        ];
        let stub = StubServer::start(routes).await;
        let sink = Arc::new(FakeSink::default());
        let collector = collector_for(&stub, sink.clone());
        let report = collector.poll_once(moment(0)).await;
        assert_eq!(report.admitted, 2, "both pages were read: {report:?}");
        assert_eq!(sink.admitted.lock().await.len(), 2);
    }

    #[test]
    fn the_allowance_gate_fails_closed_without_a_profile() {
        // Mutant guard (c): without the profile gate, a collector
        // with no allowance would admit DeployedAs edges.
        let empty = AdmissionProfileRegistry::default();
        assert_eq!(
            deployment_allowance(&empty, "anyone"),
            Err(CollectorError::RefusedProfile)
        );
        let profiled = AdmissionProfileRegistry::new(vec![ProducerProfile {
            principal: "collector".to_string(),
            allowances: vec![AdmissionAllowance::observed_deployment()],
        }]);
        let allowance = deployment_allowance(&profiled, "collector").expect("profiled");
        assert!(allowance.verification.proves());
        assert_eq!(
            allowance.verification.method.as_deref(),
            Some("kubernetes-api")
        );
        assert_eq!(
            allowance.accredited_relation,
            Some(RelationType::DeployedAs)
        );
        assert_eq!(
            deployment_allowance(&profiled, "someone-else"),
            Err(CollectorError::RefusedProfile)
        );
    }

    #[derive(Default)]
    struct FakeEvidenceStore {
        records: Mutex<Vec<EvidenceRecord>>,
    }

    #[async_trait]
    impl EvidenceStore for FakeEvidenceStore {
        async fn put(&self, evidence: EvidenceRecord) -> Result<EvidenceId, StoreError> {
            let id = evidence.id().clone();
            self.records.lock().await.push(evidence);
            Ok(id)
        }

        async fn get(&self, id: &EvidenceId) -> Result<Option<EvidenceRecord>, StoreError> {
            Ok(self
                .records
                .lock()
                .await
                .iter()
                .find(|record| record.id() == id)
                .cloned())
        }

        async fn find_by_external_id(
            &self,
            producer: &Producer,
            external_id: &str,
        ) -> Result<Option<EvidenceRecord>, StoreError> {
            Ok(self
                .records
                .lock()
                .await
                .iter()
                .rev()
                .find(|record| {
                    record.producer() == producer
                        && record.source().external_id.as_deref() == Some(external_id)
                })
                .cloned())
        }

        async fn evidence_of_subject(
            &self,
            _account: &str,
            _subject: &Hrn,
        ) -> Result<Vec<EvidenceRecord>, StoreError> {
            Ok(self.records.lock().await.clone())
        }
    }

    #[tokio::test]
    async fn the_ingestor_refuses_before_touching_the_store_without_a_profile() {
        let store = Arc::new(FakeEvidenceStore::default());
        let cas_dir = std::env::temp_dir().join(format!(
            "hsp475-gate-test-{}",
            std::process::id()
        ));
        let blob: Arc<dyn BlobStore> = Arc::new(
            FileBlobStore::new(&cas_dir).expect("the blob store builds"),
        );
        let ingestor = DeploymentIngestor {
            evidence: store.clone(),
            client: None,
            blob,
            profiles: AdmissionProfileRegistry::default(),
            principal: "hrn:hodei:artifacts:eu-west-1:acme:iam:user/k8s-deployment-collector"
                .to_string(),
            account: "acme".to_string(),
            region: "eu-west-1".to_string(),
            ttl: Duration::from_secs(300),
        };
        let deployment = wire::<DeploymentWire>(deployment_value(
            "web",
            "web",
            "docker.io/library/web:v1",
        ));
        let replicaset = wire::<ReplicaSetWire>(replicaset_value("web-abc", "web"));
        let pod = wire::<PodWire>(pod_value(
            "web-abc-xyz",
            "web-abc",
            "web",
            "docker.io/library/web:v1",
            &format!("docker.io/library/web@sha256:{}", hex64('a')),
        ));
        let mapped = map_namespace(
            "lab",
            "apps",
            &[deployment],
            &[replicaset],
            &[pod],
            None,
            moment(0),
            Duration::from_secs(300),
        );
        assert_eq!(
            ingestor.admit(&mapped[0]).await,
            Err(CollectorError::RefusedProfile),
            "no profile, no admission: the gate decides first"
        );
        assert!(store.records.lock().await.is_empty());
        let _ = std::fs::remove_dir_all(&cas_dir);
    }

    #[test]
    fn a_kubeconfig_context_resolves_server_ca_and_token() {
        let dir = std::env::temp_dir().join(format!("hsp475-kubeconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the temp dir");
        let ca_path = dir.join("ca.pem");
        std::fs::write(&ca_path, "-----BEGIN CERTIFICATE-----\nZm9v\n-----END CERTIFICATE-----\n")
            .expect("the CA fixture");
        let kubeconfig = dir.join("config");
        let text = format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: lab\ncontexts:\n- name: lab\n  context:\n    cluster: lab-cluster\n    user: lab-user\nclusters:\n- name: lab-cluster\n  cluster:\n    server: https://127.0.0.1:16443\n    certificate-authority: {}\nusers:\n- name: lab-user\n  user:\n    token: test-token-123\n",
            ca_path.display()
        );
        std::fs::write(&kubeconfig, text).expect("the kubeconfig fixture");
        let mut config = test_config();
        config.kubeconfig = Some(kubeconfig.to_string_lossy().into_owned());
        let connection = resolve_kube_connection(&config).expect("the kubeconfig resolves");
        assert_eq!(connection.server, "https://127.0.0.1:16443");
        assert_eq!(connection.token, "test-token-123");
        assert!(connection.ca_pem.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}







