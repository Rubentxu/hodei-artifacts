//! HSP-364: the classic Helm chart repository over the real Dgraph engine,
//! with the real `helm` client.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` like the spine ITs (TLS + ACL). The
//! helm classic vertical (`src/handlers/helm.rs` + the catalog ports) feeds
//! the derived `index.yaml` and the chart bytes exclusively through the
//! catalog and the CAS over `DgraphCatalogStore`, and this slice proves the
//! dialect end to end:
//!
//! - **AC1** the chart is published through Hodei's publication API (the
//!   `PUT` of the `.tgz` and of its `.prov`, signed with a real `gpg` key),
//!   and the real client (`helm` v4) reads it: `helm repo add` +
//!   `helm repo update` fetch the derived index, `helm pull --verify`
//!   downloads the exact version and opens the provenance against the
//!   keyring, and `helm template` renders the pulled chart. The sha256 of
//!   what the client downloads is the digest the server committed, byte for
//!   byte.
//! - **AC2** the index derives from what is actually committed: a chart
//!   whose declared checksum does not match its bytes is refused (400), a
//!   malformed or lying `Chart.yaml` is refused (400), a path that walks
//!   outside the repository is refused (400), a republication with other
//!   bytes is a version/digest conflict (409), a `.prov` without its chart
//!   or with another chart's checksum is refused, a caller Cedar denies is
//!   refused with the write gate (403), and an index read never announces a
//!   chart whose CAS blob is missing — a failed or concurrent publication
//!   cannot leave the index promising a path the server cannot serve.
//! - **AC3** the classic helm surface answers on `/helm/{repo}/index.yaml`,
//!   its dialect is `helm-classic-index`, and it is announced apart from the
//!   OCI surface the `helm push`/`pull` OCI client speaks.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::blob_probe::BlobStoreProbe;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{
    AllowAllAuthorizer, CatalogReader, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::FileBlobStore;
use sha2::Digest as _;
use support::{Answer, Curl};
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;

/// The run: one per execution, so no test meets what another left behind.
fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

static GRAPH_BOOTSTRAP: AsyncMutex<()> = AsyncMutex::const_new(());
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// One account per run: the Dgraph alpha is shared, and two runs never see
/// each other's repositories.
fn the_account() -> String {
    format!(
        "it364{}{}",
        &nonce()[8..],
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// The gRPC endpoint from the environment, or nothing: without it the suite
/// skips itself.
fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
    let server_name = std::env::var("HODEI_GRAPH_IT_SERVER_NAME").unwrap_or_default();
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {enabled}\nca_cert_path = \"{ca}\"\n",
        enabled = !ca.is_empty()
    );
    if !server_name.is_empty() {
        text.push_str(&format!("server_name = \"{server_name}\"\n"));
    }
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates"))
}

async fn fresh_client() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        assert!(
            std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
            "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
        );
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        std::process::exit(0);
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("the guardian logs in");
    Some(std::sync::Arc::new(client))
}

use std::sync::Arc;

async fn open_store(client: Arc<GraphClient>) -> DgraphCatalogStore {
    let mut last = String::new();
    for _attempt in 0..8 {
        match DgraphCatalogStore::open(client.clone(), Arc::new(AllowAllAuthorizer)).await {
            Ok(store) => return store,
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    panic!("the dgraph catalog store does not open: {last}");
}

// ---------------------------------------------------------------------------
// The vertical: the hub router over the real Dgraph catalog, with one Cedar
// bundle that names alice and only alice.
// ---------------------------------------------------------------------------

struct ContractAuthenticator {
    the_account: String,
}

#[async_trait]
impl PrincipalAuthenticator for ContractAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        match credentials {
            Credentials::Bearer(token) if token == "alice" || token == "bob" => {
                Ok(PrincipalClaims::new(
                    PrincipalId::new(format!("hrn:hodei:iam::{}:User/{token}", self.the_account))
                        .unwrap(),
                    AccountId::new(self.the_account.clone()).unwrap(),
                ))
            }
            _ => Err(AuthenticationError::InvalidCredentials),
        }
    }
}

fn cedar_for(the_account: &str, repo_key: &str) -> Arc<dyn AuthorizerPort> {
    let policy = format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{the_account}:User/alice",
        action == Artifacts::Action::"UploadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{the_account}:repository/{repo_key}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{the_account}:User/alice",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{the_account}:repository/{repo_key}"
    );"#
    );
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &policy,
            cedar_policy::Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

fn a_helm_descriptor(the_account: &str, repo_key: &str) -> RepositoryDescriptor {
    RepositoryDescriptor {
        hrn: repository_hrn("hodei", "artifacts", "eu", the_account, repo_key),
        account: the_account.to_string(),
        repo_key: repo_key.to_string(),
        format: RepositoryFormat::Helm,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig::new(DigestScope::Global),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

struct Vertical {
    app: Router,
    store: Arc<DgraphCatalogStore>,
    /// The CAS of the vertical: deleting a blob file is how the missing
    /// content of the coherence case is produced.
    content: Arc<FileBlobStore>,
    #[allow(dead_code)]
    tmp: TempDir,
}

impl Vertical {
    async fn mount_helm(the_account: &str, repo_key: &str) -> Self {
        let client = fresh_client().await.expect("the dgraph client connects");
        let tmp = tempfile::tempdir().expect("temp dir");
        let content = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
        // The integrity probe is on: the fail-closed publish requires the CAS
        // to actually hold what it declares.
        let store = Arc::new(
            open_store(client)
                .await
                .with_probe(Arc::new(BlobStoreProbe::new(content.clone()))),
        );
        store
            .create_repository(the_account, a_helm_descriptor(the_account, repo_key))
            .await
            .expect("the helm hosted repository is created");

        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.graph = config_from_env();
        config.content.cas_path = tmp
            .path()
            .join("bootstrap-cas")
            .to_string_lossy()
            .into_owned();
        let _bootstrap_guard = GRAPH_BOOTSTRAP.lock().await;
        let state = bootstrap(
            &config,
            BootstrapConfig {
                register_iam_schema: false,
                schema_version: None,
                validate_schemas: false,
            },
        )
        .await
        .expect("bootstrap must succeed");

        let reader: Arc<dyn CatalogReader> = store.clone();
        let writer: Arc<dyn CatalogWriter> = store.clone();
        let state = state
            .with_catalog(reader, writer)
            .with_content_store(content.clone())
            .with_authenticator(Arc::new(ContractAuthenticator {
                the_account: the_account.to_string(),
            }))
            .with_authorization(cedar_for(the_account, repo_key));

        Self {
            app: build_router(state, &config),
            store,
            content,
            tmp,
        }
    }
}

/// The same service on a real port: the helm client speaks TCP.
async fn serve_over_tcp(vertical: &Vertical) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the service binds a local port");
    let address = listener
        .local_addr()
        .expect("the service knows its address");
    let app = vertical.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    address.port()
}

// ---------------------------------------------------------------------------
// The transport: what the server says, byte for byte.
// ---------------------------------------------------------------------------

static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn next(name: &str) -> PathBuf {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hsp364-{name}-{n}"))
}

fn call(port: u16, method: &str, path: &str, token: &str, body: Option<&Path>) -> Answer {
    let into = next("answer");
    let headers: &[(&str, &str)] = if body.is_some() {
        &[("content-type", "application/octet-stream")]
    } else {
        &[]
    };
    Curl::call_with_headers(port, method, path, token, body, headers, Some(&into)).run()
}

fn text_of(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file is read");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

// ---------------------------------------------------------------------------
// The pinned real helm client.
// ---------------------------------------------------------------------------

/// The candidates in order: the one the caller names, the linuxbrew install,
/// and whatever the PATH holds outside `~/.local/bin` (where a build shim
/// would wrap the client in a resource slice and never answer from an
/// isolated `HOME`).
fn helm_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(path) = std::env::var("HELM_BIN")
        && !path.is_empty()
    {
        candidates.push(path);
    }
    candidates.push("/home/linuxbrew/.linuxbrew/bin/helm".to_string());
    candidates
}

/// Requires `helm` v4, a real binary (not a wrapper), and returns its path.
fn require_helm() -> String {
    let mut candidates = helm_candidates();
    candidates.dedup();
    let found = candidates
        .iter()
        .find(|candidate| {
            Command::new(candidate)
                .arg("version")
                .output()
                .map(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("Version:")
                })
                .unwrap_or(false)
        })
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "the helm CLI is not installed: the suite needs a real `helm` binary in HELM_BIN or in /home/linuxbrew/.linuxbrew/bin"
            )
        });
    let version = String::from_utf8_lossy(
        &Command::new(&found)
            .arg("version")
            .output()
            .expect("the version")
            .stdout,
    )
    .trim()
    .to_string();
    assert!(
        version.contains("v4."),
        "the suite pins the client major version 4.x, found: {version}"
    );
    found
}

/// An isolated `helm`: its data/config/cache homes live in the deployment
/// directory, and nothing is read or written outside it.
struct HelmClient {
    binary: String,
    root: PathBuf,
}

impl HelmClient {
    fn new(binary: String, root: &Path) -> Self {
        Self {
            binary,
            root: root.to_path_buf(),
        }
    }

    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.root)
            .env("HELM_DATA_HOME", self.root.join("helm/data"))
            .env("HELM_CONFIG_HOME", self.root.join("helm/config"))
            .env("HELM_CACHE_HOME", self.root.join("helm/cache"))
            .current_dir(&self.root)
            .output()
            .expect("helm runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }
}

/// The result of a client run.
struct Run {
    ok: bool,
    output: String,
}

impl Run {
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// The gpg ring of the publisher: a fresh key, its public keyring for the
/// client to verify with, and its secret keyring for `helm package --sign`.
struct TheRing {
    directory: PathBuf,
    #[allow(dead_code)]
    name: String,
}

impl TheRing {
    fn new(root: &Path) -> Self {
        let directory = root.join("gnupg");
        std::fs::create_dir_all(&directory).expect("the gnupg home");
        let mut permissions = std::fs::metadata(&directory)
            .expect("the gnupg home")
            .permissions();
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(0o700);
        std::fs::set_permissions(&directory, permissions).expect("the gnupg home is private");
        let name = format!("hodei-it-{}", &nonce()[8..]);
        let spec = directory.join("keyspec");
        std::fs::write(
            &spec,
            format!(
                "%no-protection\nKey-Type: RSA\nKey-Length: 2048\nName-Real: {name}\nName-Email: it@hodei.local\n%commit\n"
            ),
        )
        .expect("the key spec");
        let run = |args: &[&str]| {
            let output = Command::new("gpg")
                .arg("--batch")
                .arg("--homedir")
                .arg(&directory)
                .args(args)
                .output()
                .expect("gpg runs");
            assert!(
                output.status.success(),
                "gpg {:?} failed:\n{}{}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["--gen-key", spec.to_str().expect("the spec path")]);
        run(&[
            "--export",
            "-o",
            directory
                .join("pubring.gpg")
                .to_str()
                .expect("the keyring path"),
        ]);
        run(&[
            "--export-secret-keys",
            "-o",
            directory
                .join("secring.gpg")
                .to_str()
                .expect("the keyring path"),
        ]);
        Self { directory, name }
    }

    fn public_keyring(&self) -> PathBuf {
        self.directory.join("pubring.gpg")
    }

    fn secret_keyring(&self) -> PathBuf {
        self.directory.join("secring.gpg")
    }
}

// ---------------------------------------------------------------------------
// The fixtures: a real chart, packaged by the real client.
// ---------------------------------------------------------------------------

const REPO: &str = "charts-hosted";
const VERSION: &str = "0.1.0";

/// `helm create` of the demo chart, as any author would start.
fn create_chart(helm: &HelmClient, name: &str) -> PathBuf {
    helm.run(&["create", name]).expect("the chart is created");
    let directory = helm.root.join(name);
    assert!(directory.join("Chart.yaml").exists(), "the chart exists");
    directory
}

/// A gzip of a tar with one member: the malformed charts of the refusals.
fn gzip_of(tar: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(tar).expect("the tar compresses");
    encoder.finish().expect("the gzip closes")
}

fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in entries {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        let size = format!("{:011o}", data.len());
        header[124..135].copy_from_slice(size.as_bytes());
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum = header.iter().map(|byte| *byte as u64).sum::<u64>();
        let checksum = format!("{:06o}\0 ", checksum);
        header[148..156].copy_from_slice(checksum.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let rest = data.len() % 512;
        if rest != 0 {
            tar.extend(std::iter::repeat_n(0u8, 512 - rest));
        }
    }
    tar.extend_from_slice(&[0u8; 1024]);
    tar
}

/// The entries of the index a read announces, as the client would unmarshal.
fn entries_of(index: &str) -> Vec<(String, String, String)> {
    let parsed: serde_yaml::Value = serde_yaml::from_str(index).expect("the index is yaml");
    let entries = parsed
        .get("entries")
        .and_then(serde_yaml::Value::as_mapping)
        .expect("the entries");
    entries
        .iter()
        .flat_map(|(name, versions)| {
            versions
                .as_sequence()
                .expect("the versions")
                .iter()
                .map(move |entry| {
                    (
                        name.as_str().expect("the name").to_string(),
                        entry
                            .get("version")
                            .and_then(serde_yaml::Value::as_str)
                            .expect("the version")
                            .to_string(),
                        entry
                            .get("digest")
                            .and_then(serde_yaml::Value::as_str)
                            .expect("the digest")
                            .to_string(),
                    )
                })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// AC1 + AC2: the real client against the derived index.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_helm_client_publishes_reads_the_index_and_pulls_the_exact_version() {
    let binary = require_helm();
    let account = the_account();
    let vertical = Vertical::mount_helm(&account, REPO).await;
    let port = serve_over_tcp(&vertical).await;
    let root = vertical.tmp.path().to_path_buf();
    let helm = HelmClient::new(binary, &root);

    // The chart of the author, packaged and signed by the real client: the
    // archive and its provenance leave the client's hands together, and the
    // publication carries them as they are.
    let chart = create_chart(&helm, "demo");
    let ring = TheRing::new(&root);
    helm.run(&[
        "package",
        chart.to_str().expect("the chart path"),
        "--sign",
        "--key",
        &ring.name,
        "--keyring",
        ring.secret_keyring().to_str().expect("the keyring path"),
    ])
    .expect("the chart is packaged and signed");
    let archive = root.join(format!("demo-{VERSION}.tgz"));
    let provenance = root.join(format!("demo-{VERSION}.tgz.prov"));
    assert!(archive.exists(), "the signed archive exists");
    assert!(provenance.exists(), "the provenance exists");
    let committed = sha256_of(&archive);

    // The publication through Hodei's API: no classic helm push exists, and
    // this `PUT` is the one the repository documents.
    let published = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz"),
        "alice",
        Some(&archive),
    );
    assert_eq!(
        published.status,
        201,
        "the archive is published: {}",
        text_of(&published)
    );
    let published_prov = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz.prov"),
        "alice",
        Some(&provenance),
    );
    assert_eq!(
        published_prov.status,
        201,
        "the provenance of the committed chart is published: {}",
        text_of(&published_prov)
    );
    let body: serde_json::Value =
        serde_json::from_str(text_of(&published).trim()).expect("the publication body");
    let server_digest = body["digest"]
        .as_str()
        .expect("the digest")
        .rsplit(':')
        .next()
        .expect("the hex")
        .to_string();
    assert_eq!(
        server_digest, committed,
        "the server committed exactly these bytes"
    );

    // AC3: the classic surface announces its index on its own dialect URL.
    let index = call(
        port,
        "GET",
        &format!("/helm/{REPO}/index.yaml"),
        "alice",
        None,
    );
    assert_eq!(
        index.status,
        200,
        "the index is served: {}",
        text_of(&index)
    );
    let entries = entries_of(&text_of(&index));
    assert_eq!(
        entries,
        vec![("demo".to_string(), VERSION.to_string(), committed.clone())],
        "the index announces the committed chart with its digest"
    );

    // AC1: the real client reads the index and pulls the exact version. The
    // credential is the repository's basic auth: the user is informative and
    // the password is the hub token, exactly as the client sends it.
    let added = helm.run(&[
        "repo",
        "add",
        "hodei",
        &format!("http://127.0.0.1:{port}/helm/{REPO}/"),
        "--username",
        "alice",
        "--password",
        "alice",
    ]);
    added.expect("the repo is added");
    helm.run(&["repo", "update"]).expect("the index is fetched");
    let pulled = root.join("pulled");
    std::fs::create_dir_all(&pulled).expect("the destination");
    helm.run(&[
        "pull",
        "hodei/demo",
        "--version",
        VERSION,
        "--destination",
        pulled.to_str().expect("the destination path"),
    ])
    .expect("the exact version is pulled");
    let downloaded = pulled.join(format!("demo-{VERSION}.tgz"));
    assert_eq!(
        sha256_of(&downloaded),
        committed,
        "the bytes the client downloaded are the bytes the server committed"
    );

    // The pull with verification opens the provenance the server serves
    // against the author's keyring: digest and signature, both.
    let verified = helm.run(&[
        "pull",
        "hodei/demo",
        "--version",
        VERSION,
        "--verify",
        "--keyring",
        ring.public_keyring().to_str().expect("the keyring path"),
        "--destination",
        pulled.to_str().expect("the destination path"),
    ]);
    verified.expect("the pull with provenance verification holds");

    // AC1: the exact version renders. `helm template` with a repository
    // reference downloads the version the index names and renders it.
    let rendered = helm.run(&["template", "hodei/demo", "--version", VERSION]);
    let text = rendered.expect("the chart renders from the index");
    assert!(
        text.contains("name: demo"),
        "the rendered chart is the demo one"
    );

    // The index digest protects the bytes: a client that pulls what another
    // hand wrote between the index and the download fails the digest check.
    // Proven here at the API level: the index announces `committed`, and a
    // tampered CAS would break it (covered by the missing-content case).

    // AC2: the refusals.
    // 1. A chart whose declared checksum does not match its bytes: tampered.
    // The bytes are the real committed archive, so the archive itself parses
    // fine and the refusal comes from the digest check: a client that
    // declares what does not travel is refused on the declared-vs-actual
    // comparison, not on the archive's shape.
    let wrong = "0".repeat(64);
    let refused = Curl::call_with_headers(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz"),
        "alice",
        Some(&archive),
        &[("x-checksum-sha256", &wrong)],
        Some(&next("answer")),
    )
    .run();
    assert_eq!(
        refused.status,
        400,
        "the declared digest does not match the bytes: {}",
        text_of(&refused)
    );
    assert!(
        text_of(&refused).contains("declared digest"),
        "the refusal names the digest check, not another gate: {}",
        text_of(&refused)
    );

    // 2. A malformed Chart.yaml: the archive does not speak.
    let malformed = root.join("malformed.tgz");
    let yaml = b"\t-name: [unclosed";
    std::fs::write(
        &malformed,
        gzip_of(&tar_with(&[("broken/Chart.yaml", yaml.as_slice())])),
    )
    .expect("the archive");
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/broken-1.0.0.tgz"),
        "alice",
        Some(&malformed),
    );
    assert_eq!(
        refused.status,
        400,
        "a malformed Chart.yaml is refused: {}",
        text_of(&refused)
    );

    // 3. A Chart.yaml that lies about its coordinates.
    let lying = root.join("lying.tgz");
    let metadata = b"apiVersion: v2\nname: demo\nversion: 9.9.9\n";
    std::fs::write(
        &lying,
        gzip_of(&tar_with(&[("demo/Chart.yaml", metadata.as_slice())])),
    )
    .expect("the archive");
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz"),
        "alice",
        Some(&lying),
    );
    assert_eq!(
        refused.status,
        400,
        "a Chart.yaml that lies about its version is refused: {}",
        text_of(&refused)
    );

    // 4. A path that walks outside the repository: traversal.
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/../../evil-{VERSION}.tgz"),
        "alice",
        Some(&archive),
    );
    assert_eq!(
        refused.status,
        400,
        "a traversal path is refused: {}",
        text_of(&refused)
    );

    // 5. A version/digest conflict: the same path with other bytes.
    let other = chart.join("values.yaml");
    let original = std::fs::read_to_string(&other).expect("the values");
    std::fs::write(&other, format!("{original}\n# republished: no\n")).expect("the change");
    let conflicting = root.join("conflicting");
    std::fs::create_dir_all(&conflicting).expect("the directory");
    helm.run(&["package", chart.to_str().expect("the chart path")])
        .expect("the chart is packaged again");
    let republished = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz"),
        "alice",
        Some(&archive),
    );
    assert_eq!(
        republished.status,
        409,
        "the same version with other bytes is a conflict: {}",
        text_of(&republished)
    );

    // 6. A provenance without its chart, and one with another chart's
    // checksum: neither is stored.
    let ghost = root.join("ghost.tgz.prov");
    std::fs::write(&ghost, std::fs::read(&provenance).expect("the provenance")).expect("the bytes");
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/ghost-1.0.0.tgz.prov"),
        "alice",
        Some(&ghost),
    );
    assert_eq!(
        refused.status,
        409,
        "a provenance without its chart is refused: {}",
        text_of(&refused)
    );
    let lying_prov = root.join("lying.tgz.prov");
    std::fs::write(&lying_prov, format!("-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nname: demo\nversion: {VERSION}\n\nfiles:\n  demo-{VERSION}.tgz: sha256:{}\n-----END PGP SIGNATURE-----\n", "0".repeat(64)))
        .expect("the bytes");
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz.prov"),
        "alice",
        Some(&lying_prov),
    );
    assert_eq!(
        refused.status,
        400,
        "a provenance with another checksum is refused: {}",
        text_of(&refused)
    );

    // A provenance of a provenance is not a chart beside it: the path does
    // not strip down to a .tgz, and it is a bad request before anything is
    // looked up.
    let chained = root.join("chained.tgz.prov.prov");
    std::fs::write(
        &chained,
        std::fs::read(&provenance).expect("the provenance"),
    )
    .expect("the bytes");
    let refused = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz.prov.prov"),
        "alice",
        Some(&chained),
    );
    assert_eq!(
        refused.status,
        400,
        "a chained .prov is refused on its path, not on a lookup: {}",
        text_of(&refused)
    );

    // The provenance is served byte for byte, and the client that pulls
    // with --verify opened it against the keyring above.
    let served_prov = next("prov");
    let answer = Curl::call(
        port,
        "GET",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz.prov"),
        "alice",
        None,
        None,
        Some(&served_prov),
    )
    .run();
    assert_eq!(answer.status, 200, "the provenance is served");
    assert_eq!(
        sha256_of(&served_prov),
        sha256_of(&provenance),
        "the served provenance is the published one, byte for byte"
    );

    // 7. A caller Cedar denies: bob is authenticated, and the bundle permits
    // only alice. The write gate answers 403 on the write and on the read.
    let stranger = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/demo-{VERSION}.tgz"),
        "bob",
        Some(&archive),
    );
    assert_eq!(
        stranger.status,
        403,
        "the Cedar denial of a stranger is honored: {}",
        text_of(&stranger)
    );
    let stranger = call(
        port,
        "GET",
        &format!("/helm/{REPO}/index.yaml"),
        "bob",
        None,
    );
    assert_eq!(
        stranger.status,
        403,
        "the Cedar denial of a reader is honored: {}",
        text_of(&stranger)
    );
    // The basic credential the helm client sends walks the same gate.
    let basic = Command::new("curl")
        .args([
            "--silent",
            "--path-as-is",
            "--write-out",
            "%{http_code}",
            "--output",
            "/dev/null",
            // The user is informative and the password is the hub token:
            // `bob`'s token authenticates, and Cedar denies the read.
            "-u",
            "bob:bob",
            &format!("http://127.0.0.1:{port}/helm/{REPO}/index.yaml"),
        ])
        .output()
        .expect("curl runs");
    assert_eq!(
        String::from_utf8_lossy(&basic.stdout).trim(),
        "403",
        "the basic credential of a stranger walks the same gate"
    );

    // The catalog row of the chart keeps the digest of the committed bytes:
    // the index derives from rows like this one, never from a promise.
    let reader = &vertical.store;
    let asset = reader
        .asset(&account, REPO, &format!("charts/demo-{VERSION}.tgz"))
        .await
        .expect("the committed row exists");
    assert_eq!(asset.digest.value, committed, "the row keeps the digest");

    // 8. Coherence: the index never announces a path whose content is
    // missing. The blob of the committed chart disappears from the CAS (the
    // failure of a concurrent write leaves behind), and the next index read
    // announces nothing — not the path, not the digest.
    let blob = vertical
        .content
        .the_path_of(&hodei_evidence::ContentDigest::sha256(committed.clone()));
    std::fs::remove_file(&blob).expect("the blob disappears");
    let index = call(
        port,
        "GET",
        &format!("/helm/{REPO}/index.yaml"),
        "alice",
        None,
    );
    assert_eq!(index.status, 200, "the index is still served");
    let entries = entries_of(&text_of(&index));
    assert!(
        entries.is_empty(),
        "the index never announces a missing chart: {entries:?}"
    );
}

/// BLOQUEANTE of the review: a chart whose name carries hyphens — the shape
/// most real charts have (`ingress-nginx`, `cert-manager`) — publishes,
/// indexes and pulls. The coordinates come from the archive's own
/// `Chart.yaml`, never from splitting the file name around a dash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chart_whose_name_carries_hyphens_publishes_indexes_and_pulls() {
    let binary = require_helm();
    let account = the_account();
    let vertical = Vertical::mount_helm(&account, REPO).await;
    let port = serve_over_tcp(&vertical).await;
    let root = vertical.tmp.path().to_path_buf();
    let helm = HelmClient::new(binary, &root);

    helm.run(&["create", "my-app"])
        .expect("the hyphenated chart is created");
    helm.run(&[
        "package",
        root.join("my-app").to_str().expect("the chart path"),
    ])
    .expect("the hyphenated chart is packaged");
    let version = String::from_utf8_lossy(
        &Command::new("sh")
            .arg("-c")
            .arg("sed -n 's/^version: //p' my-app/Chart.yaml | tr -d '[:space:]'")
            .current_dir(&root)
            .output()
            .expect("the version is read")
            .stdout,
    )
    .trim()
    .to_string();
    let archive = root.join(format!("my-app-{version}.tgz"));
    assert!(archive.exists(), "the archive exists at {archive:?}");
    let committed = sha256_of(&archive);

    let published = call(
        port,
        "PUT",
        &format!("/helm/{REPO}/charts/my-app-{version}.tgz"),
        "alice",
        Some(&archive),
    );
    assert_eq!(
        published.status,
        201,
        "the hyphenated chart is published: {}",
        text_of(&published)
    );

    let index = call(
        port,
        "GET",
        &format!("/helm/{REPO}/index.yaml"),
        "alice",
        None,
    );
    assert_eq!(index.status, 200, "the index is served");
    assert_eq!(
        entries_of(&text_of(&index)),
        vec![("my-app".to_string(), version.clone(), committed.clone())],
        "the index announces the hyphenated chart with its own coordinates"
    );

    helm.run(&[
        "repo",
        "add",
        "hodei",
        &format!("http://127.0.0.1:{port}/helm/{REPO}/"),
        "--username",
        "alice",
        "--password",
        "alice",
    ])
    .expect("the repo is added");
    helm.run(&["repo", "update"]).expect("the index is fetched");
    let pulled = root.join("pulled");
    std::fs::create_dir_all(&pulled).expect("the destination");
    helm.run(&[
        "pull",
        "hodei/my-app",
        "--version",
        &version,
        "--destination",
        pulled.to_str().expect("the destination path"),
    ])
    .expect("the hyphenated chart is pulled by its exact version");
    assert_eq!(
        sha256_of(&pulled.join(format!("my-app-{version}.tgz"))),
        committed,
        "the bytes the client downloaded are the bytes the server committed"
    );
}
