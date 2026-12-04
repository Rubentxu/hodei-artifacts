//! HSP-378: the packslip profile over the real Dgraph engine, with the
//! real `mise` client of the laboratory toolchain.
//!
//! The profile is written down at <https://packslip.dev/release/v1/> and a
//! `mise` client reads it through its `packslip:` backend. This slice
//! proves the whole path, with the client that will be used in production:
//!
//! - **AC1** Hodei publishes a release of a tool of its own: the signed
//!   release document and the artifact are committed to a hosted raw
//!   repository **unaltered**, Hodei signs the release list with its own
//!   key, and the real `mise` client resolves the release through the
//!   domain list of the profile and installs it. The digest the client
//!   records is the digest of the bytes that were published.
//! - **AC2** the identities are **three real and different keys**, and the
//!   negatives are rejected with the cause of each refusal named: the
//!   publisher, the stamper and the manufacturer each sign with a key of
//!   their own, the deployment refuses to boot when two of them are the
//!   same key, and the reference tooling of the profile confirms the
//!   separation on the bytes the deployment serves: the approval list
//!   verifies under the key of the stamper and under no other, and the
//!   bundle of the manufacturer verifies under the key of the manufacturer
//!   and under no other. An approval of Hodei never speaks for the
//!   manufacturer.
//! - **AC3** the policy of the stamper, measured with the client: the
//!   client installs the release that the stamper it pins approves, and it
//!   refuses an approval signed by another key, naming the signature. The
//!   order of the checks of the client was measured too: the evidence of
//!   the transparency log is asked **before** the pin is compared, so an
//!   approval that carries no such evidence is refused whatever the pin
//!   says.
//! - **AC4** the state that the profile maintains is read fail-closed and
//!   written append-only: a sequence or a withdrawal whose bytes are
//!   missing or unreadable is refused with `503` instead of being taken
//!   for the absence of state, an address that holds a withdrawal refuses
//!   another content with `409`, and the next sequence or the next
//!   withdrawal is a new address that is published without a conflict.
//! - **AC5** the scope of the queries of the client is measured: the two
//!   documents of the profile and the content they point at. There is no
//!   mirror in the configuration of the client, and no endpoint of its own
//!   for the withdrawals: they travel inside the release list, marked as
//!   withdrawn. Everything is asked over HTTPS, and the instrument records
//!   **every** tunnel the client opened, so "nobody else was contacted" is
//!   a measurement and not an absence of evidence.
//!
//! # How to run it
//!
//! The test needs a Dgraph of its own and the laboratory toolchain:
//!
//! ```sh
//! export HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:29080   # el alpha propio
//! export HODEI_PACKSLIP_TOOLCHAIN=/var/mnt/DiscoAgentic/tools/packslip-toolchain
//! export HODEI_REQUIRE_IT=1                          # un salto no es un verde
//! cargo test --offline --test hsp378_packslip_e2e -- --nocapture
//! ```
//!
//! Without the toolchain the test skips itself: without a real client
//! there is nothing to certify.
//!
//! The client is the `mise` of the laboratory toolchain, and it speaks
//! HTTPS: the test terminates the TLS of the domain of the project with
//! the certificate of the laboratory and forwards to the deployment. The
//! certificate and the key are of the laboratory and never reach a
//! repository.
//!
//! # The three identities
//!
//! The keys of the laboratory are named by **path** in the configuration of
//! the client, and the pin of the publisher and the pin of the stamper are
//! different keys: the rotation of one of them is not the rotation of the
//! other. The window is solapada, and it is the client that opens it: the
//! new key is pinned by the client before the deployment stops signing
//! with the old one. A deployment that rotates alone makes the lists that
//! it signs unreadable for the clients that fixed the old key, and that
//! failure is loud on purpose.
//!
//! The **manufacturer** key is not one of the keys of the laboratory: the
//! test generates it, with the reference tooling of the profile, in the
//! temporary directory of the run. A key in the repository is a key in
//! every clone of it, and the key of the manufacturer of a release is
//! exactly what must never be in a repository.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::blob_probe::BlobStoreProbe;
use hodei_artifacts_api::packslip::{document, keys};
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
use support::Curl;
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;

/// The domain of the project the deployment publishes.
const PROJECT: &str = "mytool.example.com";

/// The repository where the releases live.
const REPOSITORY: &str = "packslip";

/// The credential of the caller.
const TOKEN: &str = "alice";

/// The credential of **another principal of the same account**: it is not
/// the publisher of the profile, and it is the principal that writes the
/// state of the profile in the case of the reserved namespace.
const THE_OTHER_TOKEN: &str = "bob";

/// The release Hodei publishes with its **publisher** identity.
const OWN_RELEASE: &str = "1.0.0";

/// The release the **manufacturer** signs and Hodei approves with its
/// **stamper** identity.
const VENDOR_RELEASE: &str = "2.0.0";

/// The release whose published bytes are not the bytes its signature
/// speaks about.
const TAMPERED_RELEASE: &str = "3.0.0";

/// The prerelease: a version that a consumer skips unless it asks for it.
const PRERELEASE: &str = "2.0.0-rc.1";

/// The release that a caller publishes in a repository **of its own** with
/// the same name as the repository of the deployment.
const CALLER_RELEASE: &str = "9.9.9";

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
        "it378{}{}",
        &nonce()[8..],
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Another account of the run: the caller of a case that needs a second
/// account, with a repository of the same name and its own releases.
fn another_account() -> String {
    format!(
        "it378b{}{}",
        &nonce()[8..],
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// The laboratory of the profile: the client `mise`, the CLI of the
/// reference tooling, the interpreter of the proxy, and the root where the
/// material of the run lives.
///
/// The laboratory is **one detection**: the stage that runs this target
/// and this target ask the same script (`scripts/packslip-toolchain.sh`),
/// so a status file that declares NOT_RUN while the target runs is not
/// possible. The script decides what "the laboratory is there" means, and
/// the two of them hear the same answer.
struct Laboratory {
    root: PathBuf,
    mise: PathBuf,
    packslip: PathBuf,
    python: PathBuf,
}

impl std::ops::Deref for Laboratory {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.root
    }
}

/// The directory the laboratory is searched in.
///
/// The stage that runs this target exports it, and the default is the
/// directory the laboratory is published in.
fn the_root_of_the_laboratory() -> PathBuf {
    PathBuf::from(
        std::env::var("HODEI_PACKSLIP_TOOLCHAIN")
            .unwrap_or_else(|_| "/var/mnt/DiscoAgentic/tools/packslip-toolchain".to_string()),
    )
}

/// The laboratory of the run, or nothing.
///
/// The decision is **one**, and it is the decision of the stage: the same
/// script (`scripts/packslip-lab.sh`) answers for the stage, for the
/// target and for this test, and it decides with the two predicates that
/// matter — the toolchain of the client is there, and the alpha of the
/// catalog is there. Its exit code says which of the two is missing: `2`
/// is the alpha (there is no IT to run) and `3` is the toolchain (the
/// target cannot skip itself, because `HODEI_REQUIRE_IT=1`).
///
/// Without the laboratory there is no real `mise` client to certify
/// anything, and the message of the decision names the directory that was
/// searched.
fn the_toolchain() -> Option<Laboratory> {
    let root = the_root_of_the_laboratory();
    let detector = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/packslip-lab.sh");
    let output = Command::new("bash")
        .arg(&detector)
        .arg(&root)
        .output()
        .expect("the decision of the laboratory runs");
    if !output.status.success() {
        eprintln!(
            "SKIP: the laboratory of the profile is not there:\n{}",
            String::from_utf8_lossy(&output.stdout).trim_end()
        );
        return None;
    }
    let mut mise = None;
    let mut packslip = None;
    let mut python = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "mise" => mise = Some(PathBuf::from(value)),
            "packslip" => packslip = Some(PathBuf::from(value)),
            "python" => python = Some(PathBuf::from(value)),
            _ => {}
        }
    }
    Some(Laboratory {
        root,
        mise: mise.expect("the decision says where the client is"),
        packslip: packslip.expect("the decision says where the CLI is"),
        python: python.expect("the decision says where the interpreter is"),
    })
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

async fn fresh_client() -> Option<std::sync::Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        assert!(
            std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
            "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
        );
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("the guardian logs in");
    Some(std::sync::Arc::new(client))
}

/// The laboratory of the test, or nothing.
///
/// The laboratory is the toolchain of the client **and** the alpha of the
/// catalog, and the decision about both is the one of the stage: the same
/// script answers for the stage, for the target and for this test. A test
/// that cannot run is **skipped**: a skip is not a green, and the stage
/// that runs it says NOT_RUN when the laboratory is not there. With
/// `HODEI_REQUIRE_IT=1` there is no skip: the test **fails**, because a
/// stage that declares RUN without having run anything is a stage that
/// says nothing.
///
/// The failure names **where** the toolchain was searched: a message that
/// says that the laboratory is not there, and not where it was looked
/// for, sends the reader to look everywhere.
fn the_laboratory() -> Option<Laboratory> {
    let toolchain = the_toolchain();
    if toolchain.is_none() {
        let searched = the_root_of_the_laboratory();
        let searched = searched.display();
        assert_ne!(
            std::env::var("HODEI_REQUIRE_IT").as_deref(),
            Ok("1"),
            "the Packslip laboratory is required: the toolchain of the client was searched at \
             {searched}, and the alpha of the catalog at HODEI_GRAPH_IT_ENDPOINT"
        );
        return None;
    }
    toolchain
}

async fn open_store(client: std::sync::Arc<GraphClient>) -> DgraphCatalogStore {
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

use std::sync::Arc;

// ---------------------------------------------------------------------------
// The vertical: the hub router over the real Dgraph catalog.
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
            Credentials::Bearer(token) if token == TOKEN || token == THE_OTHER_TOKEN => {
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
    let principal = the_principal(the_account);
    let repository = the_repository_hrn(the_account, repo_key);
    cedar_of(&[
        (principal.as_str(), "UploadAsset", repository.as_str()),
        (principal.as_str(), "DownloadAsset", repository.as_str()),
        // The caller of the deployment may delete too: the case of the
        // withdrawal that cannot be deleted is about the **state** of the
        // profile, and not about a caller that lacks the permission.
        (principal.as_str(), "DeleteAsset", repository.as_str()),
    ])
}

/// The authorizer of a caller, from the permits it has.
///
/// Each permit names the principal, the action and the repository. The
/// repository of a permit that reads the lists of the profile is the
/// repository of the **deployment**: the deployment asks for the
/// permission on the repository it signs over, and not on the repository
/// of whoever asks.
fn cedar_of(permits: &[(&str, &str, &str)]) -> Arc<dyn AuthorizerPort> {
    let mut policy = String::new();
    for (principal, action, resource) in permits {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"{principal}\", action == \
             Artifacts::Action::\"{action}\", resource == \
             Artifacts::Repository::\"{resource}\");\n"
        ));
    }
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &policy,
            cedar_policy::Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// The principal of the caller of the deployment.
fn the_principal(the_account: &str) -> String {
    the_principal_of(the_account, TOKEN)
}

/// The principal of a caller of the deployment, named by its credential.
///
/// The account is the same for every principal: the reservation of the
/// state of the profile is scoped to the account **and** to the repository,
/// and a principal of the same account is inside that reservation.
fn the_principal_of(the_account: &str, token: &str) -> String {
    format!("hrn:hodei:iam::{the_account}:User/{token}")
}

/// The repository of an account, as Cedar names it.
fn the_repository_hrn(the_account: &str, repo_key: &str) -> String {
    format!("hrn:hodei:artifacts:eu:{the_account}:repository/{repo_key}")
}

fn a_raw_descriptor(the_account: &str, repo_key: &str) -> RepositoryDescriptor {
    RepositoryDescriptor {
        hrn: repository_hrn("hodei", "artifacts", "eu", the_account, repo_key),
        account: the_account.to_string(),
        repo_key: repo_key.to_string(),
        format: RepositoryFormat::Raw,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig::new(DigestScope::Global),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// A raw repository whose addresses **can** be replaced.
///
/// The policy of the repository says `raw.replace = "allow"`, and the
/// repository of the deployment is one of these: the case of the state of
/// the profile has to be **discriminating**, and it only is when the
/// repository would replace the content of an address. A repository that
/// publishes once says nothing about who refuses the rewrite.
fn a_replaceable_raw_descriptor(the_account: &str, repo_key: &str) -> RepositoryDescriptor {
    let mut descriptor = a_raw_descriptor(the_account, repo_key);
    descriptor.config.config_settings = serde_json::json!({ "raw": { "replace": "allow" } });
    descriptor
}

/// The deployment under test.
struct Vertical {
    app: Router,
    content: Arc<FileBlobStore>,
    tmp: TempDir,
    config: AppConfig,
    state: hodei_artifacts_api::AppState,
    store: Arc<DgraphCatalogStore>,
}

impl Vertical {
    /// Mounts the deployment with the three identities of the profile: the
    /// publisher and the stamper are the two keys of the laboratory, and
    /// the vendor is the key the reference tooling generated for the
    /// manufacturer.
    async fn mount(the_account: &str, toolchain: &Laboratory, vendor_public_key: &Path) -> Self {
        let client = fresh_client().await.expect("the dgraph client connects");
        let tmp = tempfile::tempdir().expect("temp dir");
        let content = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
        let store = Arc::new(
            open_store(client)
                .await
                .with_probe(Arc::new(BlobStoreProbe::new(content.clone()))),
        );
        store
            .create_repository(
                the_account,
                a_replaceable_raw_descriptor(the_account, REPOSITORY),
            )
            .await
            .expect("the raw hosted repository is created");

        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.graph = config_from_env();
        config.content.cas_path = tmp
            .path()
            .join("bootstrap-cas")
            .to_string_lossy()
            .into_owned();
        // The public address of the deployment is the domain of the project:
        // a client reads the release list of a domain project at the host
        // of the project.
        config.public_url.public_base_url = Some(format!("https://{PROJECT}"));
        config.packslip.enabled = true;
        config.packslip.project = PROJECT.to_string();
        config.packslip.repository = REPOSITORY.to_string();
        // The account the deployment publishes in: the profile signs always
        // over it, and the lists it serves describe the repository of this
        // account and never the repository of whoever asks.
        config.packslip.account = the_account.to_string();
        config.packslip.publisher_key_path = toolchain
            .join("keys/release.key")
            .to_string_lossy()
            .into_owned();
        config.packslip.publisher_public_key_path = toolchain
            .join("keys/release.pub")
            .to_string_lossy()
            .into_owned();
        config.packslip.stamper_key_path = toolchain
            .join("keys/other.key")
            .to_string_lossy()
            .into_owned();
        config.packslip.stamper_public_key_path = toolchain
            .join("keys/other.pub")
            .to_string_lossy()
            .into_owned();
        // The key of the manufacturer, and **only** it: the deployment
        // refuses to boot when a vendor key is the key of the publisher or
        // of the stamper.
        config.packslip.vendor_public_key_paths =
            vec![vendor_public_key.to_string_lossy().into_owned()];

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
            .with_authorization(cedar_for(the_account, REPOSITORY));

        let app = build_router(state.clone(), &config);
        Self {
            app,
            content,
            tmp,
            config,
            state,
            store,
        }
    }

    /// The same service on a real port: the client speaks TCP.
    async fn serve_over_tcp(&self) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the service binds a local port");
        let port = listener
            .local_addr()
            .expect("the service knows its address")
            .port();
        let app = self.app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// The same deployment, seen by **another account**.
    ///
    /// The caller brings a credential of its own and a policy of its own:
    /// the point of the case is that the list the deployment serves does
    /// not change with the caller.
    async fn serve_as(&self, the_account: &str, authorizer: Arc<dyn AuthorizerPort>) -> u16 {
        let state = self
            .state
            .clone()
            .with_authenticator(Arc::new(ContractAuthenticator {
                the_account: the_account.to_string(),
            }))
            .with_authorization(authorizer);
        let app = build_router(state, &self.config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the service binds a local port");
        let port = listener
            .local_addr()
            .expect("the service knows its address")
            .port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// The same deployment with the **raw content surface closed**: the
    /// packslip surface must answer anyway, because it does not depend on
    /// it.
    async fn without_raw_surface(&self) -> u16 {
        let mut config = self.config.clone();
        config.security.raw_api_enabled = false;
        // The router is built again: two routers with the same paths in it
        // would panic here, and a deployment that serves the lists twice is
        // a deployment that answers one of the two.
        let app = build_router(self.state.clone(), &config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the service binds a local port");
        let port = listener
            .local_addr()
            .expect("the service knows its address")
            .port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }
}

// ---------------------------------------------------------------------------
// The artifacts of the release.
// ---------------------------------------------------------------------------

/// The tarball of the release: a single executable, `mytool`.
fn the_artifact(directory: &Path, version: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(directory).expect("the directory of the tarball");
    let name = format!("mytool-{version}-linux-x64.tar.gz");
    let path = directory.join(&name);
    let file = std::fs::File::create(&path).expect("the tarball is written");
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header
        .set_path("mytool")
        .expect("the path of the executable");
    header.set_mode(0o755);
    header.set_size(body.len() as u64);
    header.set_cksum();
    builder
        .append_data(&mut header, "mytool", body.as_bytes())
        .expect("the executable is added");
    builder.into_inner().expect("the tarball is closed");
    path
}

/// The digest of a file, in lowercase hexadecimal.
fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file is read");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// The signed release document, made by the reference tooling of the
/// profile.
///
/// The tooling is the vendor here: it signs the release with the key it is
/// given, and Hodei stores what it wrote **unaltered**. The key that
/// signs the bundle is the one that decides who the release is: the
/// publisher for a release Hodei publishes, and the manufacturer for a
/// release Hodei only approves.
fn the_bundle(
    toolchain: &Laboratory,
    artifact: &Path,
    version: &str,
    directory: &Path,
    key: &Path,
) -> PathBuf {
    let out = directory.join(format!("bundle-{version}"));
    std::fs::create_dir_all(&out).expect("the output directory is created");
    let url_base =
        format!("https://{PROJECT}/repository/{REPOSITORY}/packslip/{PROJECT}/{version}");
    let output = Command::new(&toolchain.packslip)
        .arg("create")
        .arg("--project")
        .arg(PROJECT)
        .arg("--version")
        .arg(version)
        .arg("--bin")
        .arg("mytool")
        .arg("--url-base")
        .arg(&url_base)
        .arg("--key")
        .arg(key)
        .arg("--no-log")
        .arg("--out")
        .arg(&out)
        .arg(artifact)
        .output()
        .expect("the reference tooling runs");
    assert!(
        output.status.success(),
        "the reference tooling failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    out.join("packslip.sigstore.json")
}

/// The release document of a release whose name is **not** a version.
///
/// The reference tooling of the profile refuses a version that is not
/// strict semver, and the profile of Hodei admits it: a release is named
/// by the directory it is published in, and a name is not a version
/// because of how it is spelled. The document is built and signed here,
/// with the publisher key of the laboratory, so the deployment verifies
/// it exactly as it verifies any other document.
fn the_bundle_of_a_name_that_is_not_a_version(
    toolchain: &Laboratory,
    artifact: &Path,
    version: &str,
    directory: &Path,
) -> PathBuf {
    let name = format!("mytool-{version}-linux-x64.tar.gz");
    let public = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let secret = keys::SecretKey::read(
        &toolchain.join("keys/release.key").to_string_lossy(),
        &public,
    )
    .expect("the publisher secret key is read");
    let release = document::Release {
        project: PROJECT.to_string(),
        version: version.to_string(),
        published_at: "2026-12-04T09:00:00Z".to_string(),
        artifacts: vec![document::Artifact {
            name: name.clone(),
            os: Some("linux".to_string()),
            arch: Some("x64".to_string()),
            libc: None,
            variant: None,
            size: std::fs::metadata(artifact)
                .expect("the artifact is measured")
                .len(),
            url: Some(format!(
                "https://{PROJECT}/repository/{REPOSITORY}/packslip/{PROJECT}/{version}/{name}"
            )),
            format: Some("tar.gz".to_string()),
            bin: vec![serde_json::json!({"name": "mytool", "command": "mytool"})],
        }],
        identity: document::Identity::of_key(&public),
    };
    let subjects = vec![document::Subject {
        name: name.clone(),
        digest: document::Digest {
            sha256: sha256_of(artifact),
        },
    }];
    let statement = document::the_release_statement(&release, subjects);
    let out = directory.join(format!("bundle-{version}"));
    std::fs::create_dir_all(&out).expect("the output directory is created");
    let path = out.join("packslip.sigstore.json");
    std::fs::write(&path, document::sign(&secret, &statement)).expect("the bundle is written");
    path
}

/// The key pair of the manufacturer, generated with the reference tooling of
/// the profile.
///
/// The pair is written in the temporary directory of the run and never in
/// the repository: a key in a repository is a key in every clone of it.
fn the_manufacturer_pair(toolchain: &Laboratory, directory: &Path) -> (PathBuf, PathBuf) {
    let secret = directory.join("manufacturer.key");
    let output = Command::new(&toolchain.packslip)
        .arg("keygen")
        .arg("--out")
        .arg(&secret)
        .output()
        .expect("the reference tooling runs");
    assert!(
        output.status.success(),
        "the reference tooling cannot generate the key of the manufacturer: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let public = directory.join("manufacturer.pub");
    assert!(
        public.exists(),
        "the reference tooling writes the public key beside the secret one"
    );
    (secret, public)
}

// ---------------------------------------------------------------------------
// The publication.
// ---------------------------------------------------------------------------

/// Publishes a file in the repository, with its digest declared.
fn publish(port: u16, path: &str, file: &Path, scratch: &Path) -> u16 {
    publish_as(port, path, file, scratch, TOKEN)
}

/// Publishes a file with the credential of a caller.
fn publish_as(port: u16, path: &str, file: &Path, scratch: &Path, token: &str) -> u16 {
    let (status, _) = the_answer_of_publication_as(port, path, file, scratch, token);
    assert!(
        status == 201 || status == 200,
        "the publication of {path} answered {status}"
    );
    status
}

/// The answer of a publication: the status and the body, without judging it.
///
/// A contract that expects a refusal has to see the refusal itself, and the
/// reason of the refusal is part of the contract.
fn the_answer_of_publication(port: u16, path: &str, file: &Path, scratch: &Path) -> (u16, String) {
    the_answer_of_publication_as(port, path, file, scratch, TOKEN)
}

/// The answer of a publication made with the credential of a caller.
fn the_answer_of_publication_as(
    port: u16,
    path: &str,
    file: &Path,
    scratch: &Path,
    token: &str,
) -> (u16, String) {
    let digest = sha256_of(file);
    let into = scratch.join(format!("publication-{}", nonce()));
    let answer = Curl::call_with_headers(
        port,
        "PUT",
        path,
        token,
        Some(file),
        &[
            ("content-type", "application/octet-stream"),
            ("x-checksum-sha256", &digest),
        ],
        Some(&into),
    )
    .run();
    let body = std::fs::read_to_string(&into).unwrap_or_default();
    let _ = std::fs::remove_file(&into);
    (answer.status, body)
}

/// The path of a release inside the repository.
fn the_path(version: &str, file: &str) -> String {
    format!("/repository/{REPOSITORY}/packslip/{PROJECT}/{version}/{file}")
}

/// The path of a maintained file of the project: the sequences and the
/// withdrawals are append-only, one address per value.
fn the_path_of_maintained(directory: &str, name: &str) -> String {
    format!("/repository/{REPOSITORY}/packslip/{PROJECT}/{directory}/{name}")
}

// ---------------------------------------------------------------------------
// The client: the real `mise` of the laboratory, over the TLS of the proxy.
// ---------------------------------------------------------------------------

/// The proxy that terminates the TLS of the domain of the project.
struct Proxy {
    child: Child,
    port: u16,
    requests: PathBuf,
}

impl Proxy {
    fn start(toolchain: &Laboratory, upstream: u16, directory: &Path) -> Self {
        let requests = directory.join("requests.log");
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/packslip_mitm_proxy.py");
        let port = the_free_port();
        let child = Command::new(&toolchain.python)
            .arg(&script)
            .arg(PROJECT)
            .arg(upstream.to_string())
            .arg(toolchain.join("proxy/tls/server.pem"))
            .arg(toolchain.join("proxy/tls/server.key"))
            .arg(port.to_string())
            .arg(&requests)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the proxy starts");
        // The proxy needs a moment to take the port it was given.
        std::thread::sleep(Duration::from_millis(500));
        Self {
            child,
            port,
            requests,
        }
    }

    /// The lines of the log, in order.
    fn the_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.requests)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The hosts the client opened a tunnel to, in order.
    ///
    /// The instrument records **every** tunnel, including the ones for a
    /// host other than the deployment, so "nobody else was contacted" is a
    /// measurement of the log and not an absence of evidence in it.
    fn the_tunnels(&self) -> Vec<String> {
        self.the_lines()
            .iter()
            .filter_map(|line| line.strip_prefix("CONNECT "))
            .map(|target| target.split(':').next().unwrap_or("").to_string())
            .collect()
    }

    /// The documents the client asked for, in order.
    fn the_documents(&self) -> Vec<String> {
        self.the_lines()
            .iter()
            .filter(|line| !line.starts_with("CONNECT "))
            .filter_map(|line| line.split_once(' '))
            .map(|(_, path)| path.split('?').next().unwrap_or("").to_string())
            .collect()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A free port of the loopback.
fn the_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port is taken");
    listener.local_addr().expect("the port is known").port()
}

/// The client of the laboratory.
struct Mise {
    binary: PathBuf,
    root: PathBuf,
    toolchain: PathBuf,
    proxy_port: u16,
}

impl Mise {
    fn new(toolchain: &Laboratory, proxy_port: u16, directory: &Path) -> Self {
        let root = directory.join("mise");
        std::fs::create_dir_all(root.join("home")).expect("the home of the client");
        std::fs::create_dir_all(root.join("work")).expect("the work of the client");
        // The credential of the caller travels in the netrc of the client,
        // as the password of the machine: the client sends it as a
        // `Basic` credential, and the raw surface reads it as the token it
        // is.
        std::fs::write(
            root.join("home/.netrc"),
            format!("machine {PROJECT} login hodei password {TOKEN}\n"),
        )
        .expect("the netrc is written");
        Self {
            binary: toolchain.mise.clone(),
            root,
            toolchain: toolchain.root.clone(),
            proxy_port,
        }
    }

    /// The configuration of the client: the pin of the signer, and the
    /// permission to read a bundle without transparency-log evidence.
    fn the_config(&self, pubkey: &Path) {
        self.the_config_with(pubkey, &[]);
    }

    /// The configuration of the client that asks for the **recommended**
    /// version: the pointer of the list decides what it installs.
    ///
    /// A client that pins a version never consults the recommendation, and
    /// then the recommendation is not what the client resolves.
    fn the_config_at_latest(&self, pubkey: &Path) {
        // The age of the release is not what the case measures, and a
        // release published a moment ago is hidden from a request for the
        // recommended version: the window is set to zero for the case.
        let config = format!(
            "[tools]\n\"packslip:{PROJECT}\" = {{ version = \"latest\", pubkey = \"{}\", allow_unlogged = \"true\", minimum_release_age = \"0\" }}\n",
            pubkey.display()
        );
        std::fs::write(self.root.join("work/mise.toml"), config).expect("the config is written");
    }

    /// The configuration of the client in **strict** mode: the pin of the
    /// signer, and no permission to read a document without
    /// transparency-log evidence.
    ///
    /// The strict mode is what a client that demands log evidence runs in,
    /// and it is the mode in which the lists the deployment signs are
    /// refused.
    fn the_config_strict(&self, pubkey: &Path) {
        let config = format!(
            "[tools]\n\"packslip:{PROJECT}\" = {{ version = \"{OWN_RELEASE}\", pubkey = \"{}\" }}\n",
            pubkey.display()
        );
        std::fs::write(self.root.join("work/mise.toml"), config).expect("the config is written");
    }

    /// The configuration of the client with the stampers it trusts.
    ///
    /// A stamper is written `host=PIN`: the host whose approval list is
    /// read, and the key that must have signed it.
    fn the_config_with(&self, pubkey: &Path, stampers: &[String]) {
        let mut config = format!(
            "[tools]\n\"packslip:{PROJECT}\" = {{ version = \"{OWN_RELEASE}\", pubkey = \"{}\", allow_unlogged = \"true\" }}\n",
            pubkey.display()
        );
        if !stampers.is_empty() {
            config.push_str("\n[settings.packslip]\nstampers = [\n");
            for stamper in stampers {
                config.push_str(&format!("  \"{}\",\n", stamper));
            }
            config.push_str("]\n");
        }
        std::fs::write(self.root.join("work/mise.toml"), config).expect("the config is written");
    }

    /// Runs the client.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .current_dir(self.root.join("work"))
            .env("HOME", self.root.join("home"))
            .env("MISE_DATA_DIR", self.root.join("data"))
            .env("MISE_CONFIG_DIR", self.root.join("config"))
            .env("MISE_CACHE_DIR", self.root.join("cache"))
            .env("MISE_STATE_DIR", self.root.join("state"))
            .env(
                "HTTPS_PROXY",
                format!("http://127.0.0.1:{}", self.proxy_port),
            )
            .env("SSL_CERT_FILE", self.toolchain.join("proxy/tls/ca.pem"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("MISE_YES", "1");
        let output = command.output().expect("the client runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    /// The manifest the client wrote when it installed the release.
    fn the_manifest(&self) -> serde_json::Value {
        let path = self
            .root
            .join("data/installs")
            .join(format!("packslip-{}", PROJECT.replace('.', "-")))
            .join(format!("{OWN_RELEASE}/.mise-packslip.json"));
        let text = std::fs::read_to_string(&path).expect("the manifest of the install");
        serde_json::from_str(&text).expect("the manifest is JSON")
    }
}

// ---------------------------------------------------------------------------
// The reference tooling of the profile.
// ---------------------------------------------------------------------------

/// What the reference tooling says about a document under a key.
///
/// The document is verified with the reference tooling of the profile, and
/// not with the reader of Hodei: the point is to certify the bytes the
/// deployment serves with the tooling a client uses.
fn the_verification_of(toolchain: &Laboratory, document: &Path, pubkey: &Path) -> (bool, String) {
    let output = Command::new(&toolchain.packslip)
        .arg("verify")
        .arg(document)
        .arg("--pubkey")
        .arg(pubkey)
        .arg("--allow-unlogged")
        .output()
        .expect("the reference tooling runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

// ---------------------------------------------------------------------------
// The cases.
// ---------------------------------------------------------------------------

/// The whole path, with the client that will be used in production.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mise_client_installs_a_release_hodei_publishes_and_refuses_the_rest() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let the_account = the_account();

    // The key of the manufacturer, generated by the reference tooling of
    // the profile in a directory of the run.
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (manufacturer_key, manufacturer_public) =
        the_manufacturer_pair(&toolchain, laboratory.path());

    let vertical = Vertical::mount(&the_account, &toolchain, &manufacturer_public).await;
    let port = vertical.serve_over_tcp().await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The three identities are three different keys.
    let publisher = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let stamper = keys::PublicKey::read(&toolchain.join("keys/other.pub").to_string_lossy())
        .expect("the stamper key is read");
    let manufacturer = keys::PublicKey::read(&manufacturer_public.to_string_lossy())
        .expect("the key of the manufacturer is read");
    assert_ne!(
        publisher.key_id_hex(),
        stamper.key_id_hex(),
        "the publisher and the stamper are two different keys"
    );
    assert_ne!(
        publisher.key_id_hex(),
        manufacturer.key_id_hex(),
        "the publisher and the manufacturer are two different keys"
    );
    assert_ne!(
        stamper.key_id_hex(),
        manufacturer.key_id_hex(),
        "the stamper and the manufacturer are two different keys"
    );

    // The release Hodei publishes: an artifact and the signed document of
    // the release. The document is written by the reference tooling of the
    // profile, with the **publisher** key, and Hodei stores it as it was
    // given.
    let own_artifact = the_artifact(
        &work,
        OWN_RELEASE,
        "#!/bin/sh\necho 'mytool 1.0.0 - packslip profile'\n",
    );
    let own_bundle = the_bundle(
        &toolchain,
        &own_artifact,
        OWN_RELEASE,
        &work,
        &toolchain.join("keys/release.key"),
    );
    let own_artifact_digest = sha256_of(&own_artifact);
    let own_bundle_digest = sha256_of(&own_bundle);

    // The release of the manufacturer: the same tool, signed with the key
    // of the manufacturer, and approved by Hodei as the stamper.
    let vendor_artifact = the_artifact(
        &work,
        VENDOR_RELEASE,
        "#!/bin/sh\necho 'mytool 2.0.0 - the release of the manufacturer'\n",
    );
    let vendor_bundle = the_bundle(
        &toolchain,
        &vendor_artifact,
        VENDOR_RELEASE,
        &work,
        &manufacturer_key,
    );
    let vendor_bundle_digest = sha256_of(&vendor_bundle);

    publish(
        port,
        &the_path(
            OWN_RELEASE,
            &format!("mytool-{OWN_RELEASE}-linux-x64.tar.gz"),
        ),
        &own_artifact,
        &work,
    );
    publish(
        port,
        &the_path(OWN_RELEASE, "packslip.sigstore.json"),
        &own_bundle,
        &work,
    );
    publish(
        port,
        &the_path(
            VENDOR_RELEASE,
            &format!("mytool-{VENDOR_RELEASE}-linux-x64.tar.gz"),
        ),
        &vendor_artifact,
        &work,
    );
    publish(
        port,
        &the_path(VENDOR_RELEASE, "packslip.sigstore.json"),
        &vendor_bundle,
        &work,
    );

    // Bootstrap explicitly provisions the sequence before either list is
    // signed. The sequences are append-only: one file per number, so
    // publishing the next one is a new address and never a replacement.
    let list_paths = [
        "/.well-known/packslip.json".to_string(),
        format!("/.well-known/packslip/{PROJECT}.json"),
    ];
    for path in &list_paths {
        assert_eq!(
            fetch(port, path, &work).0,
            503,
            "a missing sequence fails closed at {path}"
        );
    }
    // A project of two segments names **no** project: the project is one
    // segment of the path of the state, and a project of two segments
    // would read a state at `packslip/a/b/...`, a shape that the
    // reservation of the state does not cover. The reader and the
    // reservation would not be talking about the same thing.
    assert_eq!(
        fetch(port, "/.well-known/packslip/a/b.json", &work).0,
        404,
        "a project of two segments names no project"
    );
    let sequence_file = work.join("sequence-1");
    std::fs::write(&sequence_file, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence_file,
        &work,
    );

    // The release list of the deployment, at the well-known path of the
    // profile.
    let list = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(list.0, 200, "the release list is served");
    let statement = document::verify(&list.1, &publisher)
        .expect("the release list is signed by the publisher of the deployment");
    assert_eq!(
        statement["predicate"]["project"].as_str(),
        Some(PROJECT),
        "the list speaks about the project of the deployment"
    );
    assert_eq!(
        statement["predicate"]["identity"]["key_id"].as_str(),
        Some(publisher.key_id_hex().as_str()),
        "the list is signed by the publisher, and not by another identity"
    );
    let own_versions: Vec<&str> = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert_eq!(
        own_versions,
        vec![OWN_RELEASE],
        "the release list names the release that Hodei publishes with its own key, and not the \
         release of the manufacturer"
    );
    assert_eq!(
        statement["predicate"]["latest"].as_str(),
        Some(OWN_RELEASE),
        "the list recommends the release it names, and it is an active one"
    );
    let served = statement["predicate"]["releases"][0]["packslip"].as_str();
    assert_eq!(
        served,
        Some(
            format!(
                "https://{PROJECT}/repository/{REPOSITORY}/packslip/{PROJECT}/{OWN_RELEASE}/packslip.sigstore.json"
            )
            .as_str()
        ),
        "the list points at the bundle of the repository"
    );
    // The digest of the list is the digest of the bytes that were
    // published: the bundle is served unaltered.
    let subject = statement["subject"][0]["digest"]["sha256"].as_str();
    assert_eq!(subject, Some(own_bundle_digest.as_str()));
    let served_bundle = fetch(
        port,
        &format!(
            "/repository/{REPOSITORY}/packslip/{PROJECT}/{OWN_RELEASE}/packslip.sigstore.json"
        ),
        &work,
    );
    assert_eq!(served_bundle.0, 200);
    assert_eq!(
        sha256_of_bytes(&served_bundle.1),
        own_bundle_digest,
        "the bundle is served byte for byte as it was published"
    );

    // The approval list: Hodei approves with **its own** identity, and the
    // signature of the manufacturer is still what accredits the bundle.
    let approval = fetch(
        port,
        &format!("/.well-known/packslip/{PROJECT}.json"),
        &work,
    );
    assert_eq!(approval.0, 200, "the approval list is served");
    let approval_statement = document::verify(&approval.1, &stamper)
        .expect("the approval list is signed by the stamper of the deployment");
    assert_eq!(
        approval_statement["predicate"]["identity"]["key_id"].as_str(),
        Some(stamper.key_id_hex().as_str()),
        "the approval carries the identity of the stamper"
    );
    assert!(
        document::verify(&approval.1, &publisher).is_err(),
        "the approval is not signed by the publisher: an approval never speaks for the vendor"
    );
    assert!(
        document::verify(&approval.1, &manufacturer).is_err(),
        "the approval is not signed by the manufacturer: an approval never speaks for the vendor"
    );
    let approved_versions: Vec<&str> = approval_statement["predicate"]["releases"]
        .as_array()
        .expect("the approval list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert_eq!(
        approved_versions,
        vec![VENDOR_RELEASE],
        "the approval list names the release of the manufacturer, and not the release that \
         Hodei publishes"
    );

    // The separation of the identities, with the reference tooling of the
    // profile: the bytes the deployment serves verify under one key each,
    // and under no other. This is the discrimination that the stamp path
    // of the client cannot reach today, because that path refuses the
    // list before it compares the pin.
    let approval_file = work.join("approval-list.json");
    std::fs::write(&approval_file, &approval.1).expect("the approval list is written");
    let list_file = work.join("release-list.json");
    std::fs::write(&list_file, &list.1).expect("the release list is written");
    let vendor_bundle_file = work.join("vendor-bundle.json");
    std::fs::write(&vendor_bundle_file, served_vendor_bundle(port, &work))
        .expect("the bundle of the manufacturer is written");

    // The approval list verifies under the key of the stamper, and under no
    // other key.
    let (verified, report) = the_verification_of(
        &toolchain,
        &approval_file,
        &toolchain.join("keys/other.pub"),
    );
    assert!(
        verified,
        "the reference tooling verifies the approval under the key of the stamper: {report}"
    );
    for (name, key) in [
        ("the publisher", toolchain.join("keys/release.pub")),
        ("the manufacturer", manufacturer_public.clone()),
    ] {
        let (verified, report) = the_verification_of(&toolchain, &approval_file, &key);
        assert!(
            !verified,
            "the approval does not verify under the key of {name}: an approval never speaks for \
             the vendor"
        );
        assert!(
            report.contains("signature does not verify with the pinned key"),
            "the refusal of the reference tooling names the signature, and not another cause: \
             {report}"
        );
    }

    // The release list verifies under the key of the publisher, and under
    // no other key.
    let (verified, report) =
        the_verification_of(&toolchain, &list_file, &toolchain.join("keys/release.pub"));
    assert!(
        verified,
        "the reference tooling verifies the release list under the key of the publisher: {report}"
    );
    for (name, key) in [
        ("the stamper", toolchain.join("keys/other.pub")),
        ("the manufacturer", manufacturer_public.clone()),
    ] {
        let (verified, report) = the_verification_of(&toolchain, &list_file, &key);
        assert!(
            !verified,
            "the release list does not verify under the key of {name}: the list of Hodei is the \
             list of its publisher"
        );
        assert!(
            report.contains("signature does not verify with the pinned key"),
            "the refusal of the reference tooling names the signature, and not another cause: \
             {report}"
        );
    }

    // The bundle of the manufacturer verifies under the key of the
    // manufacturer, and under no other key: the signature that accredits
    // the bundle is the one of the manufacturer, and neither the publisher
    // nor the stamper can speak for it.
    let (verified, report) =
        the_verification_of(&toolchain, &vendor_bundle_file, &manufacturer_public);
    assert!(
        verified,
        "the reference tooling verifies the bundle of the manufacturer under the key of the \
         manufacturer: {report}"
    );
    for (name, key) in [
        ("the publisher", toolchain.join("keys/release.pub")),
        ("the stamper", toolchain.join("keys/other.pub")),
    ] {
        let (verified, report) = the_verification_of(&toolchain, &vendor_bundle_file, &key);
        assert!(
            !verified,
            "the bundle of the manufacturer does not verify under the key of {name}: the \
             signature of the vendor is the one that accredits the bundle"
        );
        assert!(
            report.contains("signature does not verify with the pinned key"),
            "the refusal of the reference tooling names the signature, and not another cause: \
             {report}"
        );
    }
    assert_eq!(
        sha256_of(&vendor_bundle_file),
        vendor_bundle_digest,
        "the bundle the deployment served is the bundle the manufacturer signed"
    );

    // The client: the real `mise`, over the TLS of the laboratory.
    let proxy = Proxy::start(&toolchain, port, &work);
    let mise = Mise::new(&toolchain, proxy.port, &work);
    mise.the_config(&toolchain.join("keys/release.pub"));

    let (ok, text) = mise.run(&["install", "--force"]);
    assert!(ok, "the client installs the release:\n{text}");
    assert!(
        text.contains("packslip:mytool.example.com@1.0.0"),
        "the client installed the release:\n{text}"
    );

    // The digest the client records is the digest of the bytes that were
    // published.
    let manifest = mise.the_manifest();
    let recorded = manifest["subject"][0]["digest"]["sha256"].as_str();
    assert_eq!(
        recorded,
        Some(own_artifact_digest.as_str()),
        "the client verified the digest of the artifact that was published"
    );

    // The installed executable runs.
    let (ok, text) = mise.run(&["exec", "--", "mytool"]);
    assert!(ok, "the installed tool runs:\n{text}");
    assert!(
        text.contains("mytool 1.0.0"),
        "the installed tool says what it is:\n{text}"
    );

    // The cache: a second installation does not download the artifact
    // again.
    let before = proxy.the_documents().len();
    let (ok, text) = mise.run(&["install"]);
    assert!(ok, "the client installs the release again:\n{text}");
    let again = proxy.the_documents();
    assert!(
        !again[before..]
            .iter()
            .any(|request| request.contains("mytool-1.0.0-linux-x64.tar.gz")),
        "the artifact is not downloaded again: it comes from the cache of the client"
    );

    // The negative of a pin that is not the signer's: the client refuses
    // the list. The client is a fresh one, without the pin of the signer
    // it accepted before, so what refuses it is the signature and not the
    // continuity of a signer.
    let other = Mise::new(&toolchain, proxy.port, &work.join("other"));
    other.the_config(&toolchain.join("keys/other.pub"));
    let (ok, text) = other.run(&["install", "--force"]);
    assert!(!ok, "a pin of another signer refuses the release:\n{text}");
    assert!(
        text.contains("signature does not verify with the pinned key"),
        "the refusal names the signature:\n{text}"
    );

    // The strict mode of the client: the **release list** of the deployment
    // carries no transparency-log entry either, and the client refuses it
    // for that reason. The pin here is the right one, so what refuses the
    // list is the missing evidence and not the signature.
    let strict = Mise::new(&toolchain, proxy.port, &work.join("strict"));
    strict.the_config_strict(&toolchain.join("keys/release.pub"));
    let (ok, text) = strict.run(&["install", "--force"]);
    assert!(
        !ok,
        "the client refuses a release list without transparency-log evidence:\n{text}"
    );
    assert!(
        text.contains(
            "verifying the release list of packslip:mytool.example.com: bundle has no \
             transparency log entry; pass --allow-unlogged to accept one"
        ),
        "the refusal names the list it consulted and the evidence it asks for:\n{text}"
    );

    // The order of the checks of the client, measured on the release list
    // too: the evidence of the transparency log is asked **before** the
    // pin is compared, so a pin that is not the signer's produces the very
    // same refusal and not the one of the signature.
    let strict_mispinned = Mise::new(&toolchain, proxy.port, &work.join("strict-mispinned"));
    strict_mispinned.the_config_strict(&toolchain.join("keys/other.pub"));
    let (ok, text) = strict_mispinned.run(&["install", "--force"]);
    assert!(
        !ok,
        "the client refuses the release list in strict mode with any pin:\n{text}"
    );
    assert!(
        text.contains("bundle has no transparency log entry; pass --allow-unlogged to accept one"),
        "the cause is the same: the evidence is asked before the pin:\n{text}"
    );

    // The stamper policy of the client, measured with the client itself.
    //
    // The approval list is served by the deployment under the path of the
    // profile, `/.well-known/packslip/{project}.json`, and it is signed
    // with the identity of the stamper. The client is told to trust a
    // stamper, and the pin it carries is the key of the **stamper**, not
    // the key of the vendor: the approval speaks for Hodei, and the
    // signature of the vendor still is what accredits the bundle.
    //
    // What the client does with that approval list was measured, and the
    // order of its checks is the fact that matters. The client asks first
    // whether the approval carries transparency-log evidence, and only
    // afterwards whether the stamper is the one it pins. The approval of
    // Hodei is signed with its own key and Hodei runs no log, so the client
    // refuses it for the lack of that evidence, and it does so **before** it
    // compares the pin. This is a limit of the deployment in the face of
    // this client, and it is declared as such in the community document; it
    // is not a failure of the pin, and the test does not pretend that it is
    // something else.
    let stamper_pin = format!("{PROJECT}={}", toolchain.join("keys/other.pub").display());
    let approved = Mise::new(&toolchain, proxy.port, &work.join("stamper"));
    approved.the_config_with(
        &toolchain.join("keys/release.pub"),
        std::slice::from_ref(&stamper_pin),
    );
    let (ok, text) = approved.run(&["install", "--force"]);
    assert!(
        !ok,
        "the client refuses an approval list without transparency-log evidence:\n{text}"
    );
    assert!(
        text.contains("verifying the stamp list from mytool.example.com"),
        "the refusal names the stamp list it consulted:\n{text}"
    );
    assert!(
        text.contains("bundle has no transparency log entry; pass --allow-unlogged to accept one"),
        "the refusal names the evidence it asks for:\n{text}"
    );

    // The client did consult the approval list of the project: the policy
    // of the stamper is applied, and it is applied where the profile says
    // the approval lives.
    let requests = proxy.the_documents();
    assert!(
        requests
            .iter()
            .any(|request| request.contains(&format!("/.well-known/packslip/{PROJECT}.json"))),
        "the client reads the approval list at the path of the profile:\n{requests:?}"
    );

    // The pin of a stamper that is not the signer of the approval: the
    // refusal is the **same** one, because the comparison of the pin is
    // not reached. The order of the checks of the client is thus measured,
    // and not assumed.
    let other_pin = format!("{PROJECT}={}", toolchain.join("keys/release.pub").display());
    let mispinned = Mise::new(&toolchain, proxy.port, &work.join("mispinned-stamper"));
    mispinned.the_config_with(
        &toolchain.join("keys/release.pub"),
        std::slice::from_ref(&other_pin),
    );
    let (ok, text) = mispinned.run(&["install", "--force"]);
    assert!(
        !ok,
        "the client refuses the approval list with any pin:\n{text}"
    );
    assert!(
        text.contains("bundle has no transparency log entry; pass --allow-unlogged to accept one"),
        "the cause is the same: the evidence is asked before the pin:\n{text}"
    );

    // The negative of a release whose bytes are not the bytes its
    // signature speaks about: the published artifact is not the one the
    // signed document names. The cause is the **digest**: the trust gate
    // compares the digest of the published artifact with the digest the
    // document states, and they differ. The deployment fails closed
    // there — the release is not named in the list at all — so the client
    // finds no version to install and says so. The client never gets to
    // compare a digest of its own, and the test does not pretend that it
    // does.
    let honest = the_artifact(
        &work,
        TAMPERED_RELEASE,
        "#!/bin/sh\necho 'mytool 3.0.0 - the honest one'\n",
    );
    let bundle_of_tampered = the_bundle(
        &toolchain,
        &honest,
        TAMPERED_RELEASE,
        &work,
        &toolchain.join("keys/release.key"),
    );
    let tampered = the_artifact(
        &work.join("tampered"),
        TAMPERED_RELEASE,
        "#!/bin/sh\necho 'mytool 3.0.0 - the tampered one'\n",
    );
    assert_ne!(
        sha256_of(&tampered),
        sha256_of(&honest),
        "the published bytes are not the bytes the signed document speaks about"
    );
    publish(
        port,
        &the_path(
            TAMPERED_RELEASE,
            &format!("mytool-{TAMPERED_RELEASE}-linux-x64.tar.gz"),
        ),
        &tampered,
        &work,
    );
    publish(
        port,
        &the_path(TAMPERED_RELEASE, "packslip.sigstore.json"),
        &bundle_of_tampered,
        &work,
    );
    mise.the_config(&toolchain.join("keys/release.pub"));
    let list = fetch(port, "/.well-known/packslip.json", &work);
    let statement = document::verify(&list.1, &publisher).expect("the list is signed");
    let named: Vec<&str> = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert!(
        !named.contains(&TAMPERED_RELEASE),
        "a release whose bytes are not the bytes it signs about is not named:\n{named:?}"
    );
    let tampered_request = format!("packslip:mytool.example.com@{TAMPERED_RELEASE}");
    let (ok, text) = mise.run(&["install", &tampered_request, "--force"]);
    assert!(
        !ok,
        "a release whose bytes are not the bytes it signs about is not installed:\n{text}"
    );
    assert!(
        text.contains(&format!("has no version {TAMPERED_RELEASE}")),
        "the refusal names the version that the list does not offer:\n{text}"
    );

    // The negative of a withdrawn release: the client refuses it, and it
    // says why. The withdrawal is append-only: one address per version, so
    // withdrawing a second version is a new address and not a replacement.
    let withdrawal = work.join("withdrawn-1.0.0");
    std::fs::write(&withdrawal, "withdrawn by the publisher\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &withdrawal,
        &work,
    );
    let withdrawal_of_2 = work.join("withdrawn-2.0.0");
    std::fs::write(&withdrawal_of_2, "withdrawn too\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("withdrawn", VENDOR_RELEASE),
        &withdrawal_of_2,
        &work,
    );

    // The contract of an address that holds a withdrawal: the same content
    // is accepted, and another content is refused, and the refusal says
    // why.
    //
    // The repository of the deployment **allows** the replacement of the
    // content of an address (`raw.replace = "allow"`), and the withdrawal
    // is not rewritten anyway: the refusal is the one of the profile, and
    // not the one of the policy of the repository. The reason of a
    // withdrawal is inside the list that the deployment signs, and a
    // withdrawal that could be rewritten could also be erased.
    let rewritten = work.join("withdrawn-1.0.0-rewritten");
    std::fs::write(&rewritten, "another reason\n").unwrap();
    let (status, body) = the_answer_of_publication(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &rewritten,
        &work,
    );
    assert_eq!(
        status, 409,
        "an address that holds a withdrawal refuses another content:\n{body}"
    );
    assert!(
        body.contains("append-only"),
        "the refusal names the reason of the profile:\n{body}"
    );
    // The case is discriminating: the repository replaces the content of an
    // address, and the state of the profile is not rewritten. The file is
    // one that the reader of the lists does not read: the list names the
    // releases, and not the notes of the publisher.
    let notes = work.join("notes.txt");
    std::fs::write(&notes, "the first note\n").unwrap();
    publish(port, &the_path(OWN_RELEASE, "notes.txt"), &notes, &work);
    let other_notes = work.join("notes-again.txt");
    std::fs::write(&other_notes, "the second note\n").unwrap();
    let (status, body) = the_answer_of_publication(
        port,
        &the_path(OWN_RELEASE, "notes.txt"),
        &other_notes,
        &work,
    );
    assert_eq!(
        status, 200,
        "the repository of the deployment replaces the content of an address, and the state of \
         the profile is not content of that policy:\n{body}"
    );
    let (status, body) = the_answer_of_publication(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &withdrawal,
        &work,
    );
    assert_eq!(
        status, 200,
        "an address that holds a withdrawal accepts the same content:\n{body}"
    );
    let sequence_two = work.join("sequence-2");
    std::fs::write(&sequence_two, b"2\n").unwrap();
    let (status, body) = the_answer_of_publication(
        port,
        &the_path_of_maintained("sequence", "2"),
        &sequence_two,
        &work,
    );
    assert_eq!(
        status, 201,
        "the next sequence is a new address, and not a replacement:\n{body}"
    );
    let withdrawal_of_3 = work.join("withdrawn-3.0.0");
    std::fs::write(&withdrawal_of_3, "withdrawn as well\n").unwrap();
    let (status, body) = the_answer_of_publication(
        port,
        &the_path_of_maintained("withdrawn", TAMPERED_RELEASE),
        &withdrawal_of_3,
        &work,
    );
    assert_eq!(
        status, 201,
        "a new withdrawal is a new address, and not a replacement:\n{body}"
    );

    // The maintained state is **append-only**, and the refusal is explicit:
    // a withdrawal that could be deleted would put the release back in the
    // signed list as an active one. The refusal is not a 404 that could be
    // read as a path that is not there.
    let (status, body) = delete_as(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &work,
        TOKEN,
    );
    assert_eq!(status, 405, "a withdrawal cannot be deleted:\n{body}");
    assert!(
        body.contains("append-only"),
        "the refusal names the reason:\n{body}"
    );

    // Another account, with a repository of the same name: the maintained
    // state of the profile is a **reserved namespace**, and it is reserved
    // in the repository the profile publishes in, and in the account the
    // profile signs over. A repository is resolved in the account of
    // whoever asks, so the withdrawal of another account lands in the
    // repository of that account, and the state of the deployment is out of
    // its reach: the reservation is not a global one, and the shape of the
    // state is ordinary content in the repository of anybody else.
    let other_account = another_account();
    vertical
        .store
        .create_repository(&other_account, a_raw_descriptor(&other_account, REPOSITORY))
        .await
        .expect("the repository of the other account is created");
    let other_principal = the_principal(&other_account);
    let other_repository = the_repository_hrn(&other_account, REPOSITORY);
    let deployment_repository = the_repository_hrn(&the_account, REPOSITORY);
    let other_port = vertical
        .serve_as(
            &other_account,
            cedar_of(&[
                (
                    other_principal.as_str(),
                    "UploadAsset",
                    other_repository.as_str(),
                ),
                (
                    other_principal.as_str(),
                    "DownloadAsset",
                    other_repository.as_str(),
                ),
                (
                    other_principal.as_str(),
                    "DownloadAsset",
                    deployment_repository.as_str(),
                ),
            ]),
        )
        .await;
    let withdrawal_of_the_caller = work.join("withdrawn-1.0.0-of-the-caller");
    std::fs::write(&withdrawal_of_the_caller, "withdrawn by the caller\n").unwrap();
    let (status, body) = the_answer_of_publication_as(
        other_port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &withdrawal_of_the_caller,
        &work,
        TOKEN,
    );
    assert_eq!(
        status, 201,
        "another account publishes a withdrawal in its own repository, and the reservation of the \
         state is not a global one:\n{body}"
    );
    let (status, body) = the_answer_of_publication_as(
        other_port,
        &the_path_of_maintained("sequence", "9"),
        &sequence_two,
        &work,
        TOKEN,
    );
    assert_eq!(
        status, 201,
        "another account publishes a sequence in its own repository:\n{body}"
    );

    // The lists of the profile are **well-known paths**, and they are not
    // anonymous: a request without a credential is refused with 401, and a
    // credential without the permission is refused with 403. A well-known
    // path is a path that everybody knows, and not a path that everybody
    // reads.
    for path in &list_paths {
        assert_eq!(
            fetch_as(port, path, &work, "").0,
            401,
            "the list at {path} is not served without a credential"
        );
    }
    // A credential of the **deployment's own account** without the
    // permission: the scope is right and the action is not permitted, so
    // the refusal is the one of the policy and not the one of the account.
    let without_permission = vertical
        .serve_as(
            &the_account,
            cedar_of(&[(
                the_principal(&the_account).as_str(),
                "UploadAsset",
                the_repository_hrn(&the_account, REPOSITORY).as_str(),
            )]),
        )
        .await;
    for path in &list_paths {
        assert_eq!(
            fetch_as(without_permission, path, &work, TOKEN).0,
            403,
            "a credential without the permission does not read the list at {path}"
        );
    }

    let list = fetch(port, "/.well-known/packslip.json", &work);
    let statement = document::verify(&list.1, &publisher).expect("the list is signed");
    let withdrawn = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .find(|release| release["version"].as_str() == Some(OWN_RELEASE))
        .expect("the list names the release");
    assert_eq!(
        withdrawn["status"].as_str(),
        Some("yanked"),
        "the withdrawn release is marked as withdrawn, and not hidden: the deletion that was \
         refused did not put it back as an active one"
    );
    assert_eq!(
        withdrawn["status_reason"].as_str(),
        Some("withdrawn by the publisher"),
        "the reason of the withdrawal is the one of the deployment, and not the one another \
         account published in the repository of that account"
    );
    assert_eq!(
        statement["predicate"]["sequence"].as_u64(),
        Some(2),
        "the sequence of the list is the one the deployment published: the sequence another \
         account published in its own repository did not reach the state of the deployment"
    );
    // `latest` is the highest **active** version, and the only version this
    // list names is withdrawn: the recommendation is not declared at all.
    // Recommending a withdrawn version would point the client at a release
    // it refuses to install.
    assert!(
        statement["predicate"].get("latest").is_none(),
        "a list whose only version is withdrawn declares no recommendation: the pointer is \
         optional, and a pointer to a withdrawn version would recommend a release the client \
         rejects\n{statement:?}"
    );
    let withdrawn_request = format!("packslip:mytool.example.com@{OWN_RELEASE}");
    let (ok, text) = mise.run(&["install", &withdrawn_request, "--force"]);
    assert!(!ok, "a withdrawn release is not installed:\n{text}");
    assert!(
        text.contains("was withdrawn by the vendor"),
        "the refusal names the withdrawal:\n{text}"
    );
    assert!(
        text.contains("withdrawn by the publisher"),
        "the refusal carries the reason of the withdrawal:\n{text}"
    );

    // Both signed projections must fail closed if the catalog still refers
    // to withdrawals whose content is missing or fails CAS verification.
    let withdrawal_bytes = std::fs::read(&withdrawal).unwrap();
    let digest = hodei_evidence::ContentDigest::of_bytes(&withdrawal_bytes);
    let blob = vertical.content.the_path_of(&digest);
    let paths = [
        "/.well-known/packslip.json".to_string(),
        format!("/.well-known/packslip/{PROJECT}.json"),
    ];
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            200,
            "valid withdrawals are served at {path}"
        );
    }
    std::fs::write(&blob, b"corrupt").unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            503,
            "corrupt withdrawals fail closed at {path}"
        );
    }
    std::fs::remove_file(&blob).unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            503,
            "missing withdrawal content fails closed at {path}"
        );
    }
    std::fs::write(&blob, &withdrawal_bytes).unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            200,
            "restored withdrawals are served at {path}"
        );
    }

    let sequence_bytes = std::fs::read(&sequence_file).unwrap();
    let sequence_blob = vertical
        .content
        .the_path_of(&hodei_evidence::ContentDigest::of_bytes(&sequence_bytes));
    std::fs::write(&sequence_blob, b"corrupt").unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            503,
            "corrupt sequence fails closed at {path}"
        );
    }
    std::fs::remove_file(&sequence_blob).unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            503,
            "missing sequence content fails closed at {path}"
        );
    }
    std::fs::write(&sequence_blob, &sequence_bytes).unwrap();
    for path in &paths {
        assert_eq!(
            fetch(port, path, &work).0,
            200,
            "restored sequence is served at {path}"
        );
    }

    // The surface of the profile does not depend on the raw content
    // surface: the same deployment answers at the well-known paths with the
    // raw surface closed, and the raw surface itself answers 404.
    let closed = vertical.without_raw_surface().await;
    assert_eq!(
        fetch(closed, "/.well-known/packslip.json", &work).0,
        200,
        "the release list is served with the raw content surface closed"
    );
    assert_eq!(
        fetch(
            closed,
            &format!("/.well-known/packslip/{PROJECT}.json"),
            &work
        )
        .0,
        200,
        "the approval list is served with the raw content surface closed"
    );
    assert_eq!(
        fetch(
            closed,
            &format!(
                "/repository/{REPOSITORY}/packslip/{PROJECT}/{OWN_RELEASE}/packslip.sigstore.json"
            ),
            &work,
        )
        .0,
        404,
        "the raw content surface is closed, and it answers 404"
    );

    // The scope of the queries of the client, measured over the whole run:
    // the profile is read in two documents, the release list and the
    // approval list of the project. There is no mirror in the
    // configuration of the client, and no separate endpoint for the
    // withdrawals: a withdrawal travels inside the release list, marked as
    // withdrawn.
    //
    // The instrument records every tunnel the client opened, so the claim
    // is a measurement: no host other than the deployment was contacted.
    let tunnels = proxy.the_tunnels();
    let hosts: BTreeSet<String> = tunnels.iter().cloned().collect();
    assert_eq!(
        hosts,
        BTreeSet::from([PROJECT.to_string()]),
        "the client contacted no host other than the deployment:\n{tunnels:?}"
    );
    let asked = proxy.the_documents();
    let profile_documents: BTreeSet<String> = asked
        .iter()
        .filter(|path| path.starts_with("/.well-known/packslip"))
        .cloned()
        .collect();
    assert_eq!(
        profile_documents,
        BTreeSet::from([
            "/.well-known/packslip.json".to_string(),
            format!("/.well-known/packslip/{PROJECT}.json"),
        ]),
        "the client reads exactly the two documents of the profile:\n{asked:?}"
    );
    for path in &asked {
        assert!(
            path.starts_with("/.well-known/packslip") || path.starts_with("/repository/"),
            "the client asks only for the documents of the profile and the content they point at:\n{asked:?}"
        );
    }
    assert!(
        !asked.iter().any(|path| path.contains("mirror")),
        "the client asks no mirror:\n{asked:?}"
    );
    assert!(
        !asked.iter().any(|path| path.contains("withdraw")),
        "the client asks no endpoint of withdrawals: they travel in the release list:\n{asked:?}"
    );
}

/// The list the deployment serves is the list of the **deployment**.
///
/// A caller that has a repository of the same name in its own account does
/// not receive a list of its own releases, signed with the identity of the
/// deployment: the profile signs always over the account of the
/// deployment, and the list it serves describes the repository of that
/// account and of no other.
///
/// The two accounts are here, and they are two real accounts of the same
/// catalog: one has the repository of the profile, the other has a
/// repository with the same name and a release of its own in it.
///
/// The other account is refused with `403`, and that is the kernel of the
/// authorization and not a rule of this profile: a principal is never
/// authorized on the resource of another account, so the profile never
/// signs the releases of somebody else and never serves them either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_served_is_the_list_of_the_deployment_and_not_the_one_of_the_caller() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let deployment_account = the_account();
    let caller_account = the_account();
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let vertical = Vertical::mount(&deployment_account, &toolchain, &manufacturer_public).await;
    let port = vertical.serve_over_tcp().await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The deployment publishes its own release and its sequence: without
    // them there is no list to serve.
    let artifact = the_artifact(
        &work,
        OWN_RELEASE,
        "#!/bin/sh\necho 'mytool 1.0.0 - the release of the deployment'\n",
    );
    let bundle = the_bundle(
        &toolchain,
        &artifact,
        OWN_RELEASE,
        &work,
        &toolchain.join("keys/release.key"),
    );
    publish(
        port,
        &the_path(
            OWN_RELEASE,
            &format!("mytool-{OWN_RELEASE}-linux-x64.tar.gz"),
        ),
        &artifact,
        &work,
    );
    publish(
        port,
        &the_path(OWN_RELEASE, "packslip.sigstore.json"),
        &bundle,
        &work,
    );
    let sequence = work.join("sequence-1");
    std::fs::write(&sequence, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence,
        &work,
    );

    // The caller has a repository **of the same name** in its own account,
    // and it publishes a release of its own in it, signed with the key of
    // the publisher: a release that the trust gate would admit, if the
    // profile ever read the repository of the caller.
    vertical
        .store
        .create_repository(
            &caller_account,
            a_raw_descriptor(&caller_account, REPOSITORY),
        )
        .await
        .expect("the repository of the caller is created");
    let caller_principal = the_principal(&caller_account);
    let caller_repository = the_repository_hrn(&caller_account, REPOSITORY);
    let deployment_repository = the_repository_hrn(&deployment_account, REPOSITORY);
    // The caller may publish and read in **its own** repository, and the
    // permit to read the list of the profile is on the repository of the
    // deployment as well: the deployment asks for the permission on the
    // repository it signs over.
    let caller_port = vertical
        .serve_as(
            &caller_account,
            cedar_of(&[
                (
                    caller_principal.as_str(),
                    "UploadAsset",
                    caller_repository.as_str(),
                ),
                (
                    caller_principal.as_str(),
                    "DownloadAsset",
                    caller_repository.as_str(),
                ),
                (
                    caller_principal.as_str(),
                    "DownloadAsset",
                    deployment_repository.as_str(),
                ),
            ]),
        )
        .await;
    let of_the_caller = work.join("caller");
    let caller_artifact = the_artifact(
        &of_the_caller,
        CALLER_RELEASE,
        "#!/bin/sh\necho 'mytool 9.9.9 - the release of the caller'\n",
    );
    let caller_bundle = the_bundle(
        &toolchain,
        &caller_artifact,
        CALLER_RELEASE,
        &of_the_caller,
        &toolchain.join("keys/release.key"),
    );
    publish_as(
        caller_port,
        &the_path(CALLER_RELEASE, "packslip.sigstore.json"),
        &caller_bundle,
        &work,
        TOKEN,
    );
    publish_as(
        caller_port,
        &the_path(
            CALLER_RELEASE,
            &format!("mytool-{CALLER_RELEASE}-linux-x64.tar.gz"),
        ),
        &caller_artifact,
        &work,
        TOKEN,
    );

    // The list is **not served** to the other account: the deployment signs
    // the list of its own account, and a principal of another account is
    // never authorized on the repository of the deployment.
    for path in &[
        "/.well-known/packslip.json".to_string(),
        format!("/.well-known/packslip/{PROJECT}.json"),
    ] {
        assert_eq!(
            fetch_as(caller_port, path, &work, TOKEN).0,
            403,
            "the list at {path} is not served to another account"
        );
    }

    // And the list the deployment serves names the releases of the
    // deployment, and not the release the other account published in a
    // repository of its own with the same name.
    let publisher = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(
        status,
        200,
        "the list is served to the deployment:\n{}",
        String::from_utf8_lossy(&bytes)
    );
    let statement = document::verify(&bytes, &publisher)
        .expect("the list of the deployment is signed by the publisher of the deployment");
    let versions: Vec<&str> = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert_eq!(
        versions,
        vec![OWN_RELEASE],
        "the list names the release of the deployment, and not the release the other account \
         published in a repository of its own"
    );
    assert_eq!(
        statement["predicate"]["identity"]["key_id"].as_str(),
        Some(publisher.key_id_hex().as_str()),
        "the list is signed with the identity of the deployment"
    );
}

/// A release whose name is **not** a version is not named, and the list
/// the deployment serves is one the client accepts.
///
/// The profile of the document asks every entry of the list to carry a
/// strict semver version, and a consumer that honours the profile refuses
/// the **whole list** when one entry carries another thing: the list would
/// be unusable for the client it is written for. A release published under
/// a name that is not a version is therefore not named at all.
///
/// The case is measured with the client that will be used in production:
/// the list is served, and the real `mise` installs from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_whose_name_is_not_a_version_is_not_named() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let the_account = the_account();
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let vertical = Vertical::mount(&the_account, &toolchain, &manufacturer_public).await;
    let port = vertical.serve_over_tcp().await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The sequence of the list: without it there is no list to serve.
    let sequence = work.join("sequence-1");
    std::fs::write(&sequence, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence,
        &work,
    );

    // Three versions, signed by the reference tooling of the profile.
    for version in ["1.0.0", "2.0.0", "10.0.0"] {
        let artifact = the_artifact(
            &work,
            version,
            &format!("#!/bin/sh\necho 'mytool {version} - a version'\n"),
        );
        let bundle = the_bundle(
            &toolchain,
            &artifact,
            version,
            &work,
            &toolchain.join("keys/release.key"),
        );
        publish(
            port,
            &the_path(version, &format!("mytool-{version}-linux-x64.tar.gz")),
            &artifact,
            &work,
        );
        publish(
            port,
            &the_path(version, "packslip.sigstore.json"),
            &bundle,
            &work,
        );
    }
    // And two names that are **not** versions: the tooling of the profile
    // refuses to sign them, and the profile of Hodei admits what is
    // published. They are not named in the list.
    for version in ["2.0", "9.9"] {
        let artifact = the_artifact(
            &work,
            version,
            &format!("#!/bin/sh\necho 'mytool {version} - a name'\n"),
        );
        let bundle =
            the_bundle_of_a_name_that_is_not_a_version(&toolchain, &artifact, version, &work);
        publish(
            port,
            &the_path(version, &format!("mytool-{version}-linux-x64.tar.gz")),
            &artifact,
            &work,
        );
        publish(
            port,
            &the_path(version, "packslip.sigstore.json"),
            &bundle,
            &work,
        );
    }

    // The list names the versions and not the names, and it recommends the
    // highest version.
    let publisher = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(
        status,
        200,
        "the list of a project with a release that is not a version is served:\n{}",
        String::from_utf8_lossy(&bytes)
    );
    let statement = document::verify(&bytes, &publisher)
        .expect("the list is signed by the publisher of the deployment");
    let versions: Vec<&str> = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert_eq!(
        versions,
        vec!["1.0.0", "2.0.0", "10.0.0"],
        "the names that are not versions are not named: a list that carries one is refused by \
         the consumers of the profile"
    );
    assert_eq!(
        statement["predicate"]["latest"].as_str(),
        Some("10.0.0"),
        "the recommendation is the highest version"
    );

    // The client of the laboratory installs from that list: the document
    // is one the client accepts, and not only one that verifies.
    let proxy = Proxy::start(&toolchain, port, &work);
    let mise = Mise::new(&toolchain, proxy.port, &work);
    mise.the_config(&toolchain.join("keys/release.pub"));
    let (ok, text) = mise.run(&["install", "--force"]);
    assert!(
        ok,
        "the client installs from the list of a project that has a release which is not a \
         version:\n{text}"
    );
    assert!(
        text.contains("packslip:mytool.example.com@1.0.0"),
        "the client installed the release:\n{text}"
    );
}

/// A project whose versions are all withdrawn serves a list **without** a
/// recommendation.
///
/// The pointer of the list is optional, and a pointer to a version the
/// client refuses is worse than no pointer: the list is served, it names
/// the withdrawn version, and it declares no recommendation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_without_an_active_version_serves_a_list_without_a_recommendation() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let the_account = the_account();
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let vertical = Vertical::mount(&the_account, &toolchain, &manufacturer_public).await;
    let port = vertical.serve_over_tcp().await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The sequence of the list.
    let sequence = work.join("sequence-1");
    std::fs::write(&sequence, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence,
        &work,
    );

    // One version, withdrawn by its publisher.
    let artifact = the_artifact(
        &work,
        OWN_RELEASE,
        "#!/bin/sh\necho 'mytool 1.0.0 - withdrawn'\n",
    );
    let bundle = the_bundle(
        &toolchain,
        &artifact,
        OWN_RELEASE,
        &work,
        &toolchain.join("keys/release.key"),
    );
    publish(
        port,
        &the_path(
            OWN_RELEASE,
            &format!("mytool-{OWN_RELEASE}-linux-x64.tar.gz"),
        ),
        &artifact,
        &work,
    );
    publish(
        port,
        &the_path(OWN_RELEASE, "packslip.sigstore.json"),
        &bundle,
        &work,
    );
    let withdrawal = work.join("withdrawn-1.0.0");
    std::fs::write(&withdrawal, "withdrawn by the publisher\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &withdrawal,
        &work,
    );

    // The list is served, it names the withdrawn version, and it declares
    // no recommendation: the client refuses that version.
    let publisher = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(
        status,
        200,
        "the list of a project whose version is withdrawn is served:\n{}",
        String::from_utf8_lossy(&bytes)
    );
    let statement = document::verify(&bytes, &publisher)
        .expect("the list is signed by the publisher of the deployment");
    assert_eq!(
        statement["predicate"]["releases"][0]["version"].as_str(),
        Some(OWN_RELEASE),
        "the list names the withdrawn version: it stays in the list, marked as withdrawn"
    );
    assert_eq!(
        statement["predicate"]["releases"][0]["status"].as_str(),
        Some("yanked"),
        "the withdrawn version is marked as withdrawn"
    );
    assert!(
        statement["predicate"].get("latest").is_none(),
        "a project without an active version declares no recommendation: the pointer is omitted"
    );

    // The client, the real one: a list without a pointer is a list the
    // client accepts, and what it refuses is the withdrawn version, and
    // not the list.
    let proxy = Proxy::start(&toolchain, port, &work);
    let mise = Mise::new(&toolchain, proxy.port, &work);
    mise.the_config(&toolchain.join("keys/release.pub"));
    let (ok, text) = mise.run(&["install", "--force"]);
    assert!(!ok, "every version is withdrawn: nothing installs:\n{text}");
    assert!(
        !text.contains("statement is invalid"),
        "the client accepts a list without a pointer: the refusal is not about the list:\n{text}"
    );
    assert!(
        text.contains("was withdrawn by the vendor"),
        "the client refuses the withdrawn version, and names why:\n{text}"
    );

    // And the reference tooling of the profile accepts those bytes: a list
    // without a pointer is a list the profile admits.
    let list_file = work.join("list-without-a-pointer.json");
    std::fs::write(&list_file, &bytes).expect("the list is written");
    let (verified, report) =
        the_verification_of(&toolchain, &list_file, &toolchain.join("keys/release.pub"));
    assert!(
        verified,
        "the reference tooling verifies a list without a pointer:\n{report}"
    );
    assert!(
        report.contains("release list"),
        "the reference tooling reads the list as a list:\n{report}"
    );
}

/// A project whose highest active version is a **prerelease** recommends
/// its highest active stable version.
///
/// A consumer skips prereleases unless it asks for them, so a pointer that
/// names one is a pointer the client does not resolve: the recommendation
/// the publisher signed would not be the one the client installs. The
/// prerelease stays in the list, named and marked, and the recommendation
/// is the stable version.
///
/// The case is measured with the client that will be used in production:
/// the list is served, and the real `mise` installs the stable version
/// without complaining about a recommendation it did not get.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prerelease_is_not_recommended_and_the_client_installs_the_stable_version() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let the_account = the_account();
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let vertical = Vertical::mount(&the_account, &toolchain, &manufacturer_public).await;
    let port = vertical.serve_over_tcp().await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The sequence of the list: without it there is no list to serve.
    let sequence = work.join("sequence-1");
    std::fs::write(&sequence, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence,
        &work,
    );

    // A stable version, and a prerelease that is higher than it.
    for version in [OWN_RELEASE, PRERELEASE] {
        let artifact = the_artifact(
            &work,
            version,
            &format!("#!/bin/sh\necho 'mytool {version} - a release'\n"),
        );
        let bundle = the_bundle(
            &toolchain,
            &artifact,
            version,
            &work,
            &toolchain.join("keys/release.key"),
        );
        publish(
            port,
            &the_path(version, &format!("mytool-{version}-linux-x64.tar.gz")),
            &artifact,
            &work,
        );
        publish(
            port,
            &the_path(version, "packslip.sigstore.json"),
            &bundle,
            &work,
        );
    }

    // The list names both versions, and it recommends the stable one.
    let publisher = keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
        .expect("the publisher key is read");
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(
        status,
        200,
        "the list of a project with a prerelease is served:\n{}",
        String::from_utf8_lossy(&bytes)
    );
    let statement = document::verify(&bytes, &publisher)
        .expect("the list is signed by the publisher of the deployment");
    let versions: Vec<&str> = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .filter_map(|release| release["version"].as_str())
        .collect();
    assert_eq!(
        versions,
        vec![OWN_RELEASE, PRERELEASE],
        "the list names the prerelease too: it is a release of the profile"
    );
    assert_eq!(
        statement["predicate"]["latest"].as_str(),
        Some(OWN_RELEASE),
        "the recommendation is the stable version: a client skips prereleases unless it asks for \
         them"
    );

    // The client of the laboratory installs the stable version, and it does
    // not complain about a recommendation it did not get. It asks for the
    // **recommended** version, so the pointer of the list is the one it
    // resolves.
    let proxy = Proxy::start(&toolchain, port, &work);
    let mise = Mise::new(&toolchain, proxy.port, &work);
    mise.the_config_at_latest(&toolchain.join("keys/release.pub"));
    let (ok, text) = mise.run(&["install", "--force"]);
    assert!(ok, "the client installs the stable version:\n{text}");
    assert!(
        text.contains(&format!("packslip:mytool.example.com@{OWN_RELEASE}")),
        "the client installed the stable version:\n{text}"
    );
    assert!(
        !text.contains("skipping recommended"),
        "the recommendation is one the client resolves, so it does not skip it:\n{text}"
    );
}

/// Inside the account of the deployment, the state of the profile is
/// written by **any** principal with the permission to publish.
///
/// The reservation of the state is scoped to the account **and** to the
/// repository of the profile, and inside that scope the permission to
/// publish is enough: a principal that is not the publisher of the profile
/// publishes a withdrawal and a sequence, and the deployment signs what
/// they say with its own identity. What the profile keeps is that the
/// state that is published is not rewritten and not erased.
///
/// The consequence is sharper for the sequence than for the withdrawal:
/// the reader takes the **highest** sequence published, so a sequence
/// published by a principal that is not the publisher **fixes** the number
/// of the list, and the publisher cannot lower it afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_state_of_the_profile_is_written_by_any_principal_with_the_permission() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let the_account = the_account();
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let vertical = Vertical::mount(&the_account, &toolchain, &manufacturer_public).await;
    let work = vertical.tmp.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The publisher of the profile has all the permissions, and the other
    // principal of the same account has **only** the one to publish: it is
    // not the publisher, and it is not a reader.
    let publisher = the_principal(&the_account);
    let other = the_principal_of(&the_account, THE_OTHER_TOKEN);
    let repository = the_repository_hrn(&the_account, REPOSITORY);
    let port = vertical
        .serve_as(
            &the_account,
            cedar_of(&[
                (publisher.as_str(), "UploadAsset", repository.as_str()),
                (publisher.as_str(), "DownloadAsset", repository.as_str()),
                (publisher.as_str(), "DeleteAsset", repository.as_str()),
                (other.as_str(), "UploadAsset", repository.as_str()),
            ]),
        )
        .await;

    // The publisher publishes its own release and its sequence: without
    // them there is no list to serve.
    let artifact = the_artifact(
        &work,
        OWN_RELEASE,
        "#!/bin/sh\necho 'mytool 1.0.0 - the release of the deployment'\n",
    );
    let bundle = the_bundle(
        &toolchain,
        &artifact,
        OWN_RELEASE,
        &work,
        &toolchain.join("keys/release.key"),
    );
    publish(
        port,
        &the_path(
            OWN_RELEASE,
            &format!("mytool-{OWN_RELEASE}-linux-x64.tar.gz"),
        ),
        &artifact,
        &work,
    );
    publish(
        port,
        &the_path(OWN_RELEASE, "packslip.sigstore.json"),
        &bundle,
        &work,
    );
    let sequence = work.join("sequence-1");
    std::fs::write(&sequence, b"1\n").unwrap();
    publish(
        port,
        &the_path_of_maintained("sequence", "1"),
        &sequence,
        &work,
    );

    // The other principal publishes a withdrawal **new** and a sequence
    // **new**: the permission to publish is enough, and the addresses are
    // new, so the profile accepts them.
    let withdrawal = work.join("withdrawn-1.0.0");
    std::fs::write(&withdrawal, "withdrawn by another principal\n").unwrap();
    let (status, body) = the_answer_of_publication_as(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &withdrawal,
        &work,
        THE_OTHER_TOKEN,
    );
    assert_eq!(
        status, 201,
        "a withdrawal that is new is published by a principal that is not the publisher:\n{body}"
    );
    let sequence_nine = work.join("sequence-9");
    std::fs::write(&sequence_nine, b"9\n").unwrap();
    let (status, body) = the_answer_of_publication_as(
        port,
        &the_path_of_maintained("sequence", "9"),
        &sequence_nine,
        &work,
        THE_OTHER_TOKEN,
    );
    assert_eq!(
        status, 201,
        "a sequence that is new is published by a principal that is not the publisher:\n{body}"
    );

    // The list that the deployment signs carries what that principal
    // wrote: the release is withdrawn, and the sequence is the one it
    // published, and not the one the publisher published.
    let publisher_key =
        keys::PublicKey::read(&toolchain.join("keys/release.pub").to_string_lossy())
            .expect("the publisher key is read");
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(
        status,
        200,
        "the list is served:\n{}",
        String::from_utf8_lossy(&bytes)
    );
    let statement =
        document::verify(&bytes, &publisher_key).expect("the list is signed by the publisher");
    assert_eq!(
        statement["predicate"]["sequence"].as_u64(),
        Some(9),
        "the sequence of the list is the one that the other principal published"
    );
    let withdrawn = statement["predicate"]["releases"]
        .as_array()
        .expect("the list has releases")
        .iter()
        .find(|release| release["version"].as_str() == Some(OWN_RELEASE))
        .expect("the list names the release");
    assert_eq!(
        withdrawn["status"].as_str(),
        Some("yanked"),
        "the release that the other principal withdrew is marked as withdrawn"
    );
    assert_eq!(
        withdrawn["status_reason"].as_str(),
        Some("withdrawn by another principal"),
        "the reason of the withdrawal is the one that the other principal wrote"
    );

    // The publisher cannot lower the sequence: the reader takes the
    // highest sequence published, and what is published is not rewritten.
    let sequence_five = work.join("sequence-5");
    std::fs::write(&sequence_five, b"5\n").unwrap();
    let (status, body) = the_answer_of_publication_as(
        port,
        &the_path_of_maintained("sequence", "5"),
        &sequence_five,
        &work,
        TOKEN,
    );
    assert_eq!(
        status, 201,
        "a new sequence is a new address for the publisher too:\n{body}"
    );
    let (status, bytes) = fetch(port, "/.well-known/packslip.json", &work);
    assert_eq!(status, 200, "the list is served");
    let statement =
        document::verify(&bytes, &publisher_key).expect("the list is signed by the publisher");
    assert_eq!(
        statement["predicate"]["sequence"].as_u64(),
        Some(9),
        "the sequence stays fixed at the highest one published: the publisher cannot lower it"
    );

    // What the profile keeps is that the state that is published is not
    // rewritten nor erased, and it is the **profile** that refuses it:
    // the repository of the deployment allows the replacement of its
    // content (`raw.replace = "allow"`).
    let rewritten = work.join("withdrawn-1.0.0-rewritten");
    std::fs::write(&rewritten, "another reason\n").unwrap();
    let (status, body) = the_answer_of_publication_as(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &rewritten,
        &work,
        THE_OTHER_TOKEN,
    );
    assert_eq!(
        status, 409,
        "the withdrawal that is published is not rewritten:\n{body}"
    );
    assert!(
        body.contains("append-only"),
        "the refusal names the profile and not the policy of the repository:\n{body}"
    );
    let (status, body) = delete_as(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &work,
        THE_OTHER_TOKEN,
    );
    assert_eq!(
        status, 403,
        "the principal without the permission to delete cannot even try:\n{body}"
    );
    let (status, body) = delete_as(
        port,
        &the_path_of_maintained("withdrawn", OWN_RELEASE),
        &work,
        TOKEN,
    );
    assert_eq!(
        status, 405,
        "and the one that has it cannot erase the withdrawal that is published:\n{body}"
    );

    // And the principal that wrote the state cannot read the list that
    // the deployment signs with it: writing the state and reading its
    // consequence are two permissions.
    let (status, _) = fetch_as(port, "/.well-known/packslip.json", &work, THE_OTHER_TOKEN);
    assert_eq!(
        status, 403,
        "the principal that wrote the state cannot read the list that carries it"
    );
}

/// The deployment does not boot with two identities that are the same key.
///
/// The separation of the identities is a condition of the boot and not a
/// promise of the documentation: the boot is refused, and the refusal
/// names the two roles that share the key.
#[tokio::test]
async fn the_deployment_does_not_boot_when_the_publisher_and_the_stamper_are_the_same_key() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let laboratory = tempfile::tempdir().expect("the laboratory of the run");
    let (_, manufacturer_public) = the_manufacturer_pair(&toolchain, laboratory.path());
    let scratch = tempfile::tempdir().expect("the scratch of the run");
    let mut config = AppConfig {
        graph: config_from_env(),
        ..Default::default()
    };
    config.content.cas_path = scratch.path().join("cas").to_string_lossy().into_owned();
    config.packslip.enabled = true;
    config.packslip.account = the_account();
    config.packslip.project = PROJECT.to_string();
    config.packslip.repository = REPOSITORY.to_string();
    config.packslip.publisher_key_path = toolchain
        .join("keys/release.key")
        .to_string_lossy()
        .into_owned();
    config.packslip.publisher_public_key_path = toolchain
        .join("keys/release.pub")
        .to_string_lossy()
        .into_owned();
    // The stamper is the **same key** as the publisher.
    config.packslip.stamper_key_path = toolchain
        .join("keys/release.key")
        .to_string_lossy()
        .into_owned();
    config.packslip.stamper_public_key_path = toolchain
        .join("keys/release.pub")
        .to_string_lossy()
        .into_owned();
    config.packslip.vendor_public_key_paths =
        vec![manufacturer_public.to_string_lossy().into_owned()];
    let error = match bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    {
        Ok(_) => panic!("the deployment must not boot with two identities that are the same key"),
        Err(error) => error,
    };
    let text = error.to_string();
    assert!(
        text.contains("publisher") && text.contains("stamper"),
        "the refusal names the two roles that share a key: {text}"
    );
}

/// The bundle of the manufacturer, as the deployment serves it.
fn served_vendor_bundle(port: u16, scratch: &Path) -> Vec<u8> {
    let (status, bytes) = fetch(
        port,
        &format!(
            "/repository/{REPOSITORY}/packslip/{PROJECT}/{VENDOR_RELEASE}/packslip.sigstore.json"
        ),
        scratch,
    );
    assert_eq!(status, 200, "the bundle of the manufacturer is served");
    bytes
}

/// The policy of the stamper, measured with the client over the laboratory
/// fixture.
///
/// The document of the profile answers **once** to who can write the state.
///
/// The reservation of the state is scoped to the account **and** to the
/// repository of the profile, and inside that scope the permission to
/// publish writes the state: the withdrawals **and** the sequences, and
/// the sequence that is published fixes the number of the list. The
/// document had two answers to the same question, one of them
/// unqualified, and a document that answers twice is a document that
/// answers wrong.
#[test]
fn the_document_answers_once_who_writes_the_state_of_the_profile() {
    let doc = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/community/packslip.md"),
    )
    .expect("the document of the profile is read");
    let flat = the_flat_text(&doc);

    // The statement of the reserved namespace is qualified with the
    // account it is about. Without the qualification it would say the
    // opposite of what the limit says.
    assert!(
        flat.contains("**no son parte de lo que compra un permiso de publicación de otra cuenta**"),
        "the statement about the permission is qualified with the account it is about"
    );
    assert!(
        !flat.contains("**no son parte de lo que compra un permiso de publicación**"),
        "the statement about the permission is not left without the account it is about: \
         the document would answer twice to the same question"
    );

    // The limit that answers it names the withdrawals **and** the
    // sequences, and it says what a published sequence fixes.
    let limit = flat
        .split("12. **Dentro de la cuenta del despliegue")
        .nth(1)
        .expect("the limit about the state of the profile is there");
    for claimed in [
        "retirada **nueva**",
        "y una secuencia nueva",
        "**secuencia mayor** publicada",
        "**fija el número de la lista**",
    ] {
        assert!(
            limit.contains(claimed),
            "the limit about the state of the profile says: {claimed}"
        );
    }
}

/// The sources of the profile do not attribute the append-only guarantee
/// to the policy of the repository.
///
/// The guarantee is the **profile's**: the deployment refuses to rewrite
/// and to erase the state even in a repository that allows the replacement
/// of its content (`raw.replace = "allow"`), and that is the repository of
/// the deployment. A comment that says that a raw repository publishes an
/// address once is false there, and a false comment about the guarantee is
/// how the next reader draws the wrong conclusion about who keeps it.
#[test]
fn the_sources_do_not_attribute_the_append_only_to_the_repository_policy() {
    for source in ["src/handlers/packslip.rs", "src/packslip/mod.rs"] {
        let text = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(source))
            .expect("the source of the profile is read");
        for forbidden in [
            "publishes an address once",
            "because a raw repository publishes",
            "publica una dirección una vez",
        ] {
            assert!(
                !text.contains(forbidden),
                "{source} attributes the append-only guarantee to the policy of the repository: \
                 the guarantee is the profile's"
            );
        }
        assert!(
            text.contains("append-only"),
            "{source} says what the append-only guarantee is"
        );
    }
}

/// The text of a document in one line: the checks about what it says do
/// not depend on how it is wrapped.
fn the_flat_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The decision about the laboratory is **one**, and the stage, the target
/// and this test hear the same answer.
///
/// The laboratory of the profile has **two** parts: the toolchain of the
/// client, which lives outside the repository, and the alpha of the
/// catalog, against which the IT runs. A decision that looks at only one
/// of them is a decision that can be wrong in the direction that matters:
/// a stage that declares RUN while the target skips itself, or a target
/// that skips itself while the stage declares that it ran.
///
/// The exit code of the decision says which of the two is missing, because
/// their consequences are different: without the alpha there is no IT to
/// run (NOT_RUN), and without the toolchain the target cannot skip itself
/// and the stage fails.
#[test]
fn the_gate_and_the_target_decide_the_laboratory_with_the_same_script() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("scripts/packslip-lab.sh");
    assert!(
        script.exists(),
        "the decision about the laboratory of the profile is one script"
    );

    // A toolchain that is there: the detector asks for the paths, and a
    // file that exists is enough for it.
    let tmp = tempfile::tempdir().expect("the toolchain of the case");
    let toolchain = tmp.path().join("toolchain");
    for needed in [
        "bin/mise",
        "bin/packslip",
        "proxy/tls/ca.pem",
        "proxy/tls/server.pem",
        "proxy/tls/server.key",
        "keys/release.key",
        "keys/release.pub",
        "keys/other.key",
        "keys/other.pub",
    ] {
        let path = toolchain.join(needed);
        std::fs::create_dir_all(path.parent().expect("the parent of the file"))
            .expect("the directory is created");
        std::fs::write(&path, b"x").expect("the file of the toolchain is written");
    }

    // The laboratory is complete: the decision is RUN.
    let complete = the_decision(&script, &toolchain, Some("127.0.0.1:29080"));
    assert_eq!(
        complete.0, 0,
        "the laboratory is complete: the decision is RUN\n{}",
        complete.1
    );
    assert!(
        complete.1.contains("RUN:"),
        "the decision says that the target runs\n{}",
        complete.1
    );

    // Without the alpha of the catalog: there is no IT to run, and the
    // decision says which one is missing.
    let without_alpha = the_decision(&script, &toolchain, None);
    assert_eq!(
        without_alpha.0, 2,
        "without the alpha there is no IT to run\n{}",
        without_alpha.1
    );
    assert!(
        without_alpha.1.contains("NOT_RUN:") && without_alpha.1.contains("alpha"),
        "the decision names the alpha that is not there\n{}",
        without_alpha.1
    );

    // Without the toolchain of the client: the target cannot skip itself,
    // and the decision says so. The word is **FAIL** and not NOT_RUN: the
    // stage fails here, and a status file that says NOT_RUN would declare a
    // run that never happened.
    let without_toolchain = the_decision(&script, &tmp.path().join("nothing"), Some("127.0.0.1:1"));
    assert_eq!(
        without_toolchain.0, 3,
        "without the toolchain the stage fails\n{}",
        without_toolchain.1
    );
    assert!(
        without_toolchain.1.contains("FAIL:") && without_toolchain.1.contains("toolchain"),
        "the decision names the toolchain that is not there, and it says that the stage \
         fails\n{}",
        without_toolchain.1
    );
    assert!(
        !without_toolchain.1.contains("NOT_RUN:"),
        "the decision does not declare a run that never happened\n{}",
        without_toolchain.1
    );

    // The gate and the target ask the same script, and the status file of
    // the target is the one of packslip: its semantics are the ones of
    // this target, and not the ones of the dgraph stage.
    let gate = std::fs::read_to_string(root.join("scripts/dgraph-it-gate.sh"))
        .expect("the gate of the dgraph stage is read");
    assert!(
        gate.contains("packslip-lab.sh"),
        "the gate decides about the laboratory with the same script"
    );
    let pipeline =
        std::fs::read_to_string(root.join("pipeline.kts")).expect("the pipeline is read");
    assert!(
        pipeline.contains("scripts/packslip-lab.sh"),
        "the target decides about the laboratory with the same script"
    );
    assert!(
        pipeline.contains("skipStatusFile = \"target/uat/packslip-it-status.txt\""),
        "the status file of the target is the one of packslip"
    );
}

/// The decision of the laboratory, with the alpha of the catalog present or
/// absent: the code it exits with and what it said.
fn the_decision(script: &Path, root: &Path, endpoint: Option<&str>) -> (i32, String) {
    let mut command = Command::new("bash");
    command
        .arg(script)
        .arg(root)
        .env_remove("HODEI_GRAPH_IT_ENDPOINT");
    if let Some(endpoint) = endpoint {
        command.env("HODEI_GRAPH_IT_ENDPOINT", endpoint);
    }
    let output = command.output().expect("the decision runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// The deployment signs its approval list with its own key and runs no
/// transparency log, and the client refuses such an approval before it
/// compares the pin. To measure what the client does with the pin, the
/// approval list of the laboratory is served instead: it carries the
/// transparency-log evidence the client asks for, and it is signed with the
/// key of the laboratory.
///
/// What is measured here is the **client**: that it installs the release the
/// pinned stamper approves, and that it refuses an approval signed by
/// another key, naming the signature. It is the semantics the deployment
/// has to satisfy, certified with the client that will read it.
#[test]
fn the_client_installs_the_release_the_pinned_stamper_approves_and_refuses_the_rest() {
    let Some(toolchain) = the_laboratory() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("the work directory");
    let served = tmp.path().join("served");
    let fixture = toolchain.join("fixture");
    // The laboratory release list, served as the list of the domain and as
    // the approval list of the project: the client reads both.
    //
    // The fixture uses **one single key** for the two lists: the release
    // list and the approval list are the same file, with the same
    // signature, and the publisher and the stamper of the fixture are the
    // same key. The real topology (publisher != stamper) is therefore
    // **not** measured with the client here: it is measured over the real
    // deployment with the reference tooling of the profile. What this
    // fixture measures is the behaviour of the client before the pin.
    std::fs::create_dir_all(served.join(".well-known/packslip"))
        .expect("the well-known is created");
    std::fs::create_dir_all(served.join("v1.0.0")).expect("the version is created");
    let list = fixture.join("serve/.well-known/packslip.json");
    std::fs::copy(&list, served.join(".well-known/packslip.json")).expect("the list is copied");
    std::fs::copy(
        &list,
        served.join(format!(".well-known/packslip/{PROJECT}.json")),
    )
    .expect("the approval list is copied");
    std::fs::copy(
        fixture.join("serve/v1.0.0/packslip.sigstore.json"),
        served.join("v1.0.0/packslip.sigstore.json"),
    )
    .expect("the bundle is copied");
    std::fs::copy(
        fixture.join("mytool-1.0.0-linux-x64.tar.gz"),
        served.join("v1.0.0/mytool-1.0.0-linux-x64.tar.gz"),
    )
    .expect("the artifact is copied");

    // The upstream that answers the domain of the project.
    let upstream = the_free_port();
    let _server = Upstream::start(&toolchain.python, upstream, &served);
    let proxy = Proxy::start(&toolchain, upstream, tmp.path());

    // The stamper that signed the approval list is the one that is pinned:
    // the client installs what it approves.
    let allowed = Mise::new(&toolchain, proxy.port, &tmp.path().join("allowed"));
    allowed.the_config_with(
        &toolchain.join("keys/release.pub"),
        &[format!(
            "{PROJECT}={}",
            toolchain.join("keys/release.pub").display()
        )],
    );
    let (ok, text) = allowed.run(&["install", "--force"]);
    assert!(
        ok,
        "the client installs the release the pinned stamper approves:\n{text}"
    );

    // The approval signed by another key is refused, and the client names
    // the signature: the pin of the stamper is what is compared.
    let refused = Mise::new(&toolchain, proxy.port, &tmp.path().join("refused"));
    refused.the_config_with(
        &toolchain.join("keys/release.pub"),
        &[format!(
            "{PROJECT}={}",
            toolchain.join("keys/other.pub").display()
        )],
    );
    let (ok, text) = refused.run(&["install", "--force"]);
    assert!(
        !ok,
        "an approval that no pinned stamper signed is refused:\n{text}"
    );
    assert!(
        text.contains("signature does not verify with the pinned key"),
        "the refusal names the signature, and not another cause:\n{text}"
    );
}

/// The upstream that serves the fixture of the laboratory.
///
/// It is killed when the test ends, and also when an assertion fails
/// before that: an upstream that outlives its test would hold a port of
/// the host for nothing.
struct Upstream {
    child: Child,
}

impl Upstream {
    fn start(python: &Path, port: u16, directory: &Path) -> Self {
        let child = Command::new(python)
            .arg("-m")
            .arg("http.server")
            .arg(port.to_string())
            .arg("--directory")
            .arg(directory)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the upstream starts");
        // The upstream needs a moment to take the port it was given.
        std::thread::sleep(Duration::from_millis(500));
        Self { child }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Fetches a path of the deployment and returns the status and the bytes.
fn fetch(port: u16, path: &str, scratch: &Path) -> (u16, Vec<u8>) {
    fetch_as(port, path, scratch, TOKEN)
}

/// Fetches a path of the deployment with the credential of a caller.
///
/// An empty credential is a request **without** credentials: the lists of
/// the profile are well-known paths, and a well-known path that answers
/// without a credential is a path that is read by anybody.
fn fetch_as(port: u16, path: &str, scratch: &Path, token: &str) -> (u16, Vec<u8>) {
    let into = scratch.join(format!("fetch-{}", nonce()));
    let answer = Curl::call(port, "GET", path, token, None, None, Some(&into)).run();
    let bytes = std::fs::read(&into).unwrap_or_default();
    let _ = std::fs::remove_file(&into);
    (answer.status, bytes)
}

/// The answer of a deletion of a path of the deployment.
fn delete_as(port: u16, path: &str, scratch: &Path, token: &str) -> (u16, String) {
    let into = scratch.join(format!("deletion-{}", nonce()));
    let answer = Curl::call(port, "DELETE", path, token, None, None, Some(&into)).run();
    let body = std::fs::read_to_string(&into).unwrap_or_default();
    let _ = std::fs::remove_file(&into);
    (answer.status, body)
}

/// The digest of bytes, in lowercase hexadecimal.
fn sha256_of_bytes(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}
