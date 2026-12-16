//! HSP-475: the deployment inventory against a real cluster
//! (`hodei-lab`, microk8s) — and, when a Dgraph endpoint is offered,
//! against the real evidence pipeline too.
//!
//! Gated by `HSP475_K8S_IT=1`. Without the gate this binary prints
//! the literal `NOT_RUN` line and passes: an unrun smoke is never a
//! green check.
//!
//! What the gated run proves, in order:
//!
//! 1. In an ephemeral namespace of its own (deleted at the end,
//!    always): the RBAC manifest applies, the collector's own
//!    service-account token reads the three lists, a `whoami`
//!    deployment by tag yields a `resolved-by-running-pod`
//!    observation whose digest is the pod's `imageID` digest, an
//!    image change withdraws the previous digest and admits the
//!    new one, and deleting the deployment withdraws the claim.
//! 2. Read-only over the existing `fabric-dev` namespace: the
//!    pipelinek controller (pinned by digest in its spec, registry
//!    with a port) maps as `pinned-in-spec` with the expected
//!    digest. Nothing is written there.
//! 3. When `HODEI_GRAPH_IT_ENDPOINT` is also set: the admission
//!    lands in the evidence store with `valid_to` set, and after
//!    the TTL the record reads expired. Without the endpoint this
//!    part prints `NOT_RUN` instead of pretending.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hodei_artifacts_api::config::DeploymentsConfig;
use hodei_artifacts_api::deployment_collector::{
    CollectorError, DeploymentCollector, DeploymentSink, DeploymentWire, KubeClient,
    KubeConnection, PodWire, ReplicaSetWire, map_namespace, resolve_kube_connection,
};
use hodei_evidence::DeploymentObservation;
use tokio::sync::Mutex;

const DEPLOYMENT: &str = "whoami";
const CONTAINER: &str = "whoami";
const TAG_ONE: &str = "traefik/whoami:v1.10.3";
const TAG_TWO: &str = "traefik/whoami:v1.10.4";
const FABRIC_DIGEST_PREFIX: &str = "sha256:eff7d1b0";

#[derive(Default)]
struct RecordingSink {
    admitted: Mutex<Vec<DeploymentObservation>>,
    withdrawn: Mutex<Vec<DeploymentObservation>>,
}

#[async_trait]
impl DeploymentSink for RecordingSink {
    async fn admit(&self, observation: &DeploymentObservation) -> Result<String, CollectorError> {
        let mut admitted = self.admitted.lock().await;
        admitted.push(observation.clone());
        Ok(format!("evd-it-{}", admitted.len()))
    }

    async fn withdraw(&self, previous: &DeploymentObservation) -> Result<(), CollectorError> {
        self.withdrawn.lock().await.push(previous.clone());
        Ok(())
    }
}

fn kubectl(context: &str, args: &[&str]) -> (bool, String, String) {
    let output = Command::new("kubectl")
        .arg("--context")
        .arg(context)
        .args(args)
        .output()
        .expect("kubectl runs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn kubectl_ok(context: &str, args: &[&str]) -> String {
    let (success, stdout, stderr) = kubectl(context, args);
    assert!(success, "kubectl {args:?} failed: {stderr}");
    stdout
}

fn kubectl_stdin(context: &str, args: &[&str], input: &str) -> String {
    let mut child = Command::new("kubectl")
        .arg("--context")
        .arg(context)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kubectl runs");
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("the manifest is written");
    }
    let output = child.wait_with_output().expect("kubectl finished");
    assert!(
        output.status.success(),
        "kubectl {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// Deletes the ephemeral namespace on drop, whatever happened: a
/// failed smoke must not leave its world behind.
struct NamespaceGuard {
    context: String,
    namespace: String,
}

impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        let _ = kubectl(
            &self.context,
            &["delete", "namespace", &self.namespace, "--ignore-not-found"],
        );
    }
}

fn delete_and_verify(context: &str, namespace: &str) {
    let _ = kubectl(
        context,
        &["delete", "namespace", namespace, "--ignore-not-found=true"],
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let (success, _, stderr) = kubectl(context, &["get", "namespace", namespace]);
        if !success && stderr.contains("not found") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the namespace {namespace} was not deleted within the budget"
        );
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn pod_image_id(context: &str, namespace: &str) -> Option<String> {
    let (_, stdout, _) = kubectl(
        context,
        &[
            "get",
            "pods",
            "-n",
            namespace,
            "-l",
            "app=whoami",
            "-o",
            "jsonpath={.items[0].status.containerStatuses[0].imageID}",
        ],
    );
    let image_id = stdout.trim().to_string();
    (!image_id.is_empty()).then_some(image_id)
}

async fn wait_until<F, Fut>(what: &str, budget: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + budget;
    loop {
        if check().await {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
}

fn base_config(context: &str, namespaces: Vec<String>) -> DeploymentsConfig {
    let kubeconfig = std::env::var("HSP475_KUBECONFIG").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{home}/.kube/config")
    });
    DeploymentsConfig {
        enabled: true,
        account: "acme".to_string(),
        region: "eu-west-1".to_string(),
        cluster_id: context.to_string(),
        namespaces,
        principal: String::new(),
        kubeconfig: Some(kubeconfig),
        kubeconfig_context: Some(context.to_string()),
        sa_token_path: None,
        poll_interval_secs: 60,
        ttl_secs: 300,
    }
}

#[tokio::test]
async fn the_deployment_inventory_against_the_real_cluster() {
    if std::env::var("HSP475_K8S_IT").as_deref() != Ok("1") {
        eprintln!(
            "NOT_RUN hsp475_deployment_inventory_it: HSP475_K8S_IT is not set; the Kubernetes smoke did not run"
        );
        return;
    }
    let context =
        std::env::var("HSP475_KUBE_CONTEXT").unwrap_or_else(|_| "hodei-lab".to_string());
    let unique = format!(
        "{}-{}",
        std::process::id() % 100_000,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1000)
            .unwrap_or(0)
    );
    let namespace = format!("hsp475-it-{unique}");
    let _guard = NamespaceGuard {
        context: context.clone(),
        namespace: namespace.clone(),
    };
    kubectl_ok(&context, &["create", "namespace", &namespace]);

    // The RBAC manifest of the deployment, retargeted at this
    // namespace, applies cleanly.
    let manifest_path = format!(
        "{}/deploy/deployment-collector/rbac.yaml",
        env!("CARGO_MANIFEST_DIR")
    );
    let manifest = std::fs::read_to_string(&manifest_path).expect("the RBAC manifest");
    let retargeted = manifest.replace("production", &namespace);
    kubectl_stdin(
        &context,
        &["apply", "-f", "-", "-n", &namespace],
        &retargeted,
    );

    // The collector's client authenticates with the service-account
    // token the manifest created: the Role alone must suffice.
    let sa_token = kubectl_ok(
        &context,
        &[
            "create",
            "token",
            "deployment-collector",
            "-n",
            &namespace,
            "--duration=600s",
        ],
    );
    let sa_token = sa_token.trim().to_string();
    assert!(!sa_token.is_empty(), "the service account issued a token");
    let resolved = resolve_kube_connection(&base_config(&context, vec![namespace.clone()]))
        .expect("the kubeconfig resolves");
    let sa_client = KubeClient::new(KubeConnection {
        server: resolved.server.clone(),
        token: sa_token,
        ca_pem: resolved.ca_pem.clone(),
    })
    .expect("the collector client builds");

    // whoami by tag: the runtime resolves the digest.
    let deployment_yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {DEPLOYMENT}\n  labels:\n    app: {DEPLOYMENT}\nspec:\n  replicas: 1\n  selector:\n    matchLabels:\n      app: {DEPLOYMENT}\n  template:\n    metadata:\n      labels:\n        app: {DEPLOYMENT}\n    spec:\n      containers:\n        - name: {CONTAINER}\n          image: {TAG_ONE}\n          ports:\n            - containerPort: 80\n"
    );
    kubectl_stdin(&context, &["apply", "-f", "-", "-n", &namespace], &deployment_yaml);
    wait_until("a whoami pod with an imageID", Duration::from_secs(180), || async {
        pod_image_id(&context, &namespace).is_some()
    })
    .await;
    let first_image_id = pod_image_id(&context, &namespace).expect("the first imageID");
    let first_digest = hodei_evidence::domain::standards::deployment_observation::digest_from_image_id(
        &first_image_id,
    )
    .expect("the imageID carries a digest")
    .to_string();

    let sink = Arc::new(RecordingSink::default());
    let collector = DeploymentCollector::new(
        sa_client,
        sink.clone(),
        &base_config(&context, vec![namespace.clone()]),
    );
    wait_until("the first observation admitted", Duration::from_secs(120), || async {
        collector.poll_once(chrono::Utc::now()).await;
        !sink.admitted.lock().await.is_empty()
    })
    .await;
    {
        let admitted = sink.admitted.lock().await;
        let observation = &admitted[admitted.len() - 1];
        assert_eq!(observation.effective_digest, first_digest);
        assert_eq!(observation.desired_image, TAG_ONE);
        assert_eq!(
            observation.digest_provenance.as_str(),
            "resolved-by-running-pod",
            "a tag resolves through the running pod, never the spec"
        );
    }

    // Image change: the previous digest is withdrawn, the new admitted.
    kubectl_ok(
        &context,
        &[
            "set",
            "image",
            &format!("deployment/{DEPLOYMENT}"),
            &format!("{CONTAINER}={TAG_TWO}"),
            "-n",
            &namespace,
        ],
    );
    wait_until(
        "a pod with the second imageID",
        Duration::from_secs(180),
        || async {
            pod_image_id(&context, &namespace)
                .map(|image_id| image_id != first_image_id)
                .unwrap_or(false)
        },
    )
    .await;
    let second_image_id = pod_image_id(&context, &namespace).expect("the second imageID");
    let second_digest = hodei_evidence::domain::standards::deployment_observation::digest_from_image_id(
        &second_image_id,
    )
    .expect("the second imageID carries a digest")
    .to_string();
    assert_ne!(first_digest, second_digest, "the two tags resolve differently");
    wait_until(
        "the digest change admitted and withdrew",
        Duration::from_secs(120),
        || async {
            collector.poll_once(chrono::Utc::now()).await;
            let admitted = sink.admitted.lock().await;
            let withdrawn = sink.withdrawn.lock().await;
            admitted.iter().any(|o| o.effective_digest == second_digest)
                && withdrawn.iter().any(|o| o.effective_digest == first_digest)
        },
    )
    .await;

    // Deleting the deployment withdraws the remaining claim.
    kubectl_ok(
        &context,
        &["delete", "deployment", DEPLOYMENT, "-n", &namespace],
    );
    wait_until("the withdrawal by absence", Duration::from_secs(120), || async {
        collector.poll_once(chrono::Utc::now()).await;
        sink.withdrawn
            .lock()
            .await
            .iter()
            .any(|o| o.effective_digest == second_digest)
    })
    .await;
    eprintln!(
        "PART1_OK admitted={} withdrawn={} first={first_digest} second={second_digest}",
        sink.admitted.lock().await.len(),
        sink.withdrawn.lock().await.len()
    );

    // Part 2: read-only over fabric-dev. The pipelinek controller is
    // pinned by digest in its spec, from a registry with a port.
    let fabric_config = base_config(&context, vec!["fabric-dev".to_string()]);
    let fabric_connection = resolve_kube_connection(&fabric_config).expect("fabric resolves");
    let fabric_client = KubeClient::new(fabric_connection).expect("the fabric client builds");
    let (deployments, list_rv) = fabric_client
        .list_all::<DeploymentWire>("/apis/apps/v1/namespaces/fabric-dev/deployments")
        .await
        .expect("fabric-dev deployments list");
    let (replicasets, _) = fabric_client
        .list_all::<ReplicaSetWire>("/apis/apps/v1/namespaces/fabric-dev/replicasets")
        .await
        .expect("fabric-dev replicasets list");
    let (pods, _) = fabric_client
        .list_all::<PodWire>("/api/v1/namespaces/fabric-dev/pods")
        .await
        .expect("fabric-dev pods list");
    let mapped = map_namespace(
        &context,
        "fabric-dev",
        &deployments,
        &replicasets,
        &pods,
        list_rv.as_deref(),
        chrono::Utc::now(),
        Duration::from_secs(300),
    );
    let controller = mapped
        .iter()
        .find(|o| o.name == "fabric-dev-pipelinek-controller")
        .expect("the pipelinek controller maps");
    assert!(
        controller.effective_digest.starts_with(FABRIC_DIGEST_PREFIX),
        "unexpected digest {}",
        controller.effective_digest
    );
    assert_eq!(controller.digest_provenance.as_str(), "pinned-in-spec");
    eprintln!(
        "PART2_OK fabric-dev-pipelinek-controller {} pinned-in-spec (owner app={:?} instance={:?} managed_by={:?})",
        controller.effective_digest,
        controller.owner.app_name,
        controller.owner.instance,
        controller.owner.managed_by
    );

    // Part 3 needs the real evidence pipeline; without its endpoint
    // the honest answer is NOT_RUN, never a pass.
    match std::env::var("HODEI_GRAPH_IT_ENDPOINT") {
        Ok(_) => {
            part3_real_pipeline(&context).await;
        }
        Err(_) => {
            eprintln!(
                "NOT_RUN hsp475_deployment_inventory_it part3: HODEI_GRAPH_IT_ENDPOINT is not set; the TTL expiry did not run"
            );
        }
    }

    // Cleanup is verified, not assumed: the namespace is gone.
    delete_and_verify(&context, &namespace);
    eprintln!("CLEANUP_OK namespace {namespace} deleted and verified absent");
}

/// Part 3: admit one observation through the real pipeline with a
/// two-second TTL and watch the record expire.
async fn part3_real_pipeline(context: &str) {
    use hodei_artifacts_api::deployment_collector::DeploymentIngestor;
    use hodei_evidence::EvidenceStore;
    use hodei_evidence::application::admission_profile::{
        AdmissionAllowance, AdmissionProfileRegistry, ProducerProfile,
    };
    use hodei_evidence_storage::DgraphEvidenceStore;
    use hodei_graph_client::{GraphClient, GraphClientConfig};
    use hodei_hub::blob::{BlobStore, FileBlobStore};

    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").expect("checked by the caller");
    let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {}\nca_cert_path = \"{ca}\"\n",
        !ca.is_empty()
    );
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    let graph_config = GraphClientConfig::from_toml_str(&text).expect("the IT graph config");
    let mut client = GraphClient::connect(graph_config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    let client = Arc::new(client);

    let store = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    let cas_dir = std::env::temp_dir().join(format!("hsp475-it-cas-{}", std::process::id()));
    let blob: Arc<dyn BlobStore> = Arc::new(FileBlobStore::new(&cas_dir).expect("the CAS"));
    let principal =
        "hrn:hodei:artifacts:eu-west-1:acme:iam:user/k8s-deployment-collector";
    let profiles = AdmissionProfileRegistry::new(vec![ProducerProfile {
        principal: principal.to_string(),
        allowances: vec![AdmissionAllowance::observed_deployment()],
    }]);
    let ingestor = DeploymentIngestor::new(
        store.clone(),
        client.clone(),
        blob,
        profiles,
        principal.to_string(),
        "acme".to_string(),
        "eu-west-1".to_string(),
        Duration::from_secs(2),
    );

    // One mapped observation from fabric-dev (read-only there).
    let fabric_config = base_config(context, vec!["fabric-dev".to_string()]);
    let connection = resolve_kube_connection(&fabric_config).expect("fabric resolves");
    let client_kube = KubeClient::new(connection).expect("the fabric client builds");
    let (deployments, list_rv) = client_kube
        .list_all::<DeploymentWire>("/apis/apps/v1/namespaces/fabric-dev/deployments")
        .await
        .expect("fabric-dev deployments list");
    let (replicasets, _) = client_kube
        .list_all::<ReplicaSetWire>("/apis/apps/v1/namespaces/fabric-dev/replicasets")
        .await
        .expect("fabric-dev replicasets list");
    let (pods, _) = client_kube
        .list_all::<PodWire>("/api/v1/namespaces/fabric-dev/pods")
        .await
        .expect("fabric-dev pods list");
    let mapped = map_namespace(
        context,
        "fabric-dev",
        &deployments,
        &replicasets,
        &pods,
        list_rv.as_deref(),
        chrono::Utc::now(),
        Duration::from_secs(2),
    );
    let controller = mapped
        .iter()
        .find(|o| o.name == "fabric-dev-pipelinek-controller")
        .expect("the controller maps")
        .clone();
    let evidence_id = ingestor
        .admit(&controller)
        .await
        .expect("the observation is admitted through the real pipeline");
    let record = store
        .get(&hodei_evidence::EvidenceId::new(&evidence_id))
        .await
        .expect("the store answers")
        .expect("the record exists");
    let valid_to = record.valid_to().expect("the record carries valid_to");
    eprintln!(
        "PART3_OK admitted {evidence_id} valid_to={}",
        valid_to.to_rfc3339()
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        valid_to < chrono::Utc::now(),
        "after the TTL the observation reads expired"
    );
    eprintln!("PART3_OK the observation expired after its TTL");

    // The withdrawal through the same real pipeline, and the ledger
    // read back through the projector: the DeployedAs relation is
    // asserted by the admission and left without support by the
    // two-step withdrawal. (The Cedar gate of the query surface is
    // exercised by the knowledge vertical, not here.)
    ingestor
        .withdraw(&controller)
        .await
        .expect("the withdrawal lands through the real pipeline");
    let ledger =
        hodei_evidence_storage::DgraphEventLedger::open(client.clone(), "acme")
            .await
            .expect("the ledger opens");
    use hodei_evidence::{EventLedger, GraphProjector, LedgerCursor};
    let page = ledger
        .read(LedgerCursor::from_position("tenant-acme", 0), 100)
        .await
        .expect("the stream reads");
    let projector = hodei_evidence::EvidenceGraphProjector::new();
    let mut supports: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    let mut saw_deployed_as = false;
    for event in &page.events {
        let changes = projector.project(event).expect("the event projects");
        for relation in &changes.relations {
            if relation.relation == hodei_evidence::RelationType::DeployedAs {
                saw_deployed_as = true;
            }
            supports.insert((
                relation.identity(),
                relation.evidence_id.to_string(),
            ));
        }
        for withdrawal in &changes.withdrawals {
            supports.remove(&(
                withdrawal.identity(),
                withdrawal.evidence_id.to_string(),
            ));
        }
    }
    assert!(saw_deployed_as, "the admission asserted a DeployedAs relation");
    assert!(
        supports.is_empty(),
        "after the two-step withdrawal no support remains: {supports:?}"
    );
    eprintln!(
        "PART3_OK projection: DeployedAs asserted by the admission and left without support by the withdrawal ({} events read)",
        page.events.len()
    );
    let _ = std::fs::remove_dir_all(&cas_dir);
}


