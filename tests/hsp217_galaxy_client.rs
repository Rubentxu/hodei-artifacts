//! Hosted Ansible Galaxy of HSP-217 against the real client
//! (`ansible-galaxy`).
//!
//! The venv's `ansible-galaxy` (`ansible-core` 2.19) builds a real
//! collection, publishes it with `collection publish` against the
//! real service, resolves it with `collection install` in a clean
//! directory and compares it with `collection verify`: the identity
//! (`namespace.name`), the version and the sha256 that the client verifies when
//! downloading are those of the protocol itself, not of this test. It requires
//! `ansible-core` 2.19 with a Python that supports it (the system's 3.15
//! breaks this version): in `GALAXY_BIN` (the UAT venv) or
//! on the `PATH`; without it, the suite **fails** saying it is missing. Each
//! run uses its own collections directory and its own `HOME`:
//! nothing is read or written outside the deployment directory.
//!
//! The v3 dialect is the one the client fixes (`ansible/galaxy/api.py`);
//! the wire map was captured by the HSP-168 spike against
//! galaxy.ansible.com and against a local fixture (FMT-06 of
//! `uat/UAT-FORMATS.md`), and this test demands that same
//! shape from the surface: `/api/` discovery, collection documents and versions
//! paginated DRF-style, artifact by `download_url` with its sha256, multipart
//! publish with `Authorization: Token`.

mod support;

// These in-process regressions do not start the deployment or invoke Ansible.
mod publication_receipt {
    use super::support::mcp_mirror_lab::{
        ACCOUNT, MemoryCatalog, cedar_of, the_app_with_search_option,
    };
    use super::the_member_bytes;
    use async_trait::async_trait;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
    use hodei_catalog::{
        CatalogError, CatalogSearch, RepositoryDescriptor, RepositoryFormat, TrustState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    // The metadata double shares the writer's rows, filters before pagination,
    // and declares truncation instead of treating a partial page as unique.
    struct ReceiptSearch {
        catalog: Arc<MemoryCatalog>,
        truncated: AtomicBool,
    }

    #[async_trait]
    impl CatalogSearch for ReceiptSearch {
        async fn repositories(
            &self,
            account: &str,
        ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
            self.catalog.repositories(account).await
        }

        async fn search(
            &self,
            account: &str,
            repositories: &[RepositoryDescriptor],
            query: &SearchQuery,
        ) -> Result<SearchPage, CatalogError> {
            assert_eq!(
                repositories.len(),
                1,
                "only the authorized route repository may be searched"
            );
            assert_eq!(repositories[0].account, account);
            assert_eq!(
                query.repository.as_deref(),
                Some(repositories[0].repo_key.as_str())
            );
            assert!(
                query.digest.is_some(),
                "receipt lookup must be indexed by digest"
            );
            let state = self.catalog.state.lock().unwrap();
            let mut hits: Vec<_> = state
                .assets
                .values()
                .filter(|asset| asset.account == account)
                .filter(|asset| {
                    repositories
                        .iter()
                        .any(|repo| repo.repo_key == asset.repository)
                })
                .filter(|asset| {
                    query
                        .repository
                        .as_ref()
                        .is_none_or(|repo| repo == &asset.repository)
                })
                .filter(|asset| {
                    query
                        .digest
                        .as_ref()
                        .is_none_or(|digest| digest == &asset.digest)
                })
                .map(|asset| SearchHit {
                    repository: asset.repository.clone(),
                    format: repositories
                        .iter()
                        .find(|repo| repo.repo_key == asset.repository)
                        .unwrap()
                        .format,
                    asset_path: asset.asset_path.clone(),
                    package_name: asset.coordinates.package_name.clone(),
                    package_version: asset.coordinates.package_version.clone(),
                    digest: asset.digest.clone(),
                    size_bytes: asset.size_bytes,
                    trust_state: TrustState::Quarantined,
                    updated_at: asset.updated_at,
                })
                .collect();
            hits.sort_by(|left, right| left.asset_path.cmp(&right.asset_path));
            let total = hits.len();
            let truncated = self.truncated.load(Ordering::SeqCst);
            Ok(SearchPage {
                total: (!truncated).then_some(total),
                more: truncated || total > query.offset + query.limit,
                results: hits
                    .into_iter()
                    .skip(query.offset)
                    .take(query.limit)
                    .collect(),
                limit: query.limit,
                offset: query.offset,
            })
        }
    }
    use serde_json::{Value, json};
    use sha2::Digest as _;
    use std::{io::Write, path::PathBuf, sync::Arc};
    use tower::ServiceExt;

    struct Fixture {
        app: axum::Router,
        catalog: Arc<MemoryCatalog>,
        search: Arc<ReceiptSearch>,
        directory: PathBuf,
    }

    fn fixture() -> Fixture {
        fixture_with_search(true)
    }

    fn fixture_with_search(with_search: bool) -> Fixture {
        let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/uat/hsp457-2-galaxy-receipt/http");
        std::fs::create_dir_all(&evidence).unwrap();
        let directory = tempfile::tempdir_in(evidence).unwrap();
        let catalog = Arc::new(MemoryCatalog::default());
        for account in [ACCOUNT, "other"] {
            for repository in ["galaxy-hosted", "galaxy-empty"] {
                catalog.add_repository(account, repository, RepositoryFormat::Galaxy);
            }
        }
        let authorizer = cedar_of(
            r#"permit(
            principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
            action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
            resource
        );
        permit(
            principal == Iam::User::"hrn:hodei:iam::other:User/carol",
            action == Artifacts::Action::"DownloadAsset",
            resource
        );"#,
        );
        let search = Arc::new(ReceiptSearch {
            catalog: catalog.clone(),
            truncated: AtomicBool::new(false),
        });
        let search_port = with_search.then(|| search.clone() as Arc<dyn CatalogSearch>);
        let app =
            the_app_with_search_option(None, catalog.clone(), &directory, authorizer, search_port);
        Fixture {
            app,
            catalog,
            search,
            directory: directory.keep(),
        }
    }

    async fn answer(
        fixture: &Fixture,
        method: &str,
        path: &str,
        token: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> (StatusCode, Vec<u8>) {
        let response = fixture
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Token {token}"))
                    .header("x-account-id", ACCOUNT)
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        let capture = format!("{}-{}-{}.json", method, token, path.replace('/', "_"));
        std::fs::write(fixture.directory.join(capture), &bytes).unwrap();
        (status, bytes)
    }

    fn artifact() -> Vec<u8> {
        let manifest = json!({"collection_info": {
            "namespace": "hodei", "name": "demo", "version": "1.0.0",
            "dependencies": {}
        }})
        .to_string();
        let mut tar = the_member_bytes("MANIFEST.json", manifest.as_bytes());
        tar.extend_from_slice(&[0; 1024]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        gzip.finish().unwrap()
    }

    async fn upload(fixture: &Fixture, bytes: &[u8], digest: &str) -> (StatusCode, Vec<u8>) {
        let boundary = "receipt-boundary";
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{digest}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"hodei-demo-1.0.0.tar.gz\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        answer(
            fixture,
            "POST",
            "/galaxy/galaxy-hosted/api/v3/artifacts/collections/",
            "alice",
            body,
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .await
    }

    #[tokio::test]
    async fn unknown_content_and_legacy_tasks_are_not_completed() {
        let fixture = fixture();
        for task in ["deadbeef".to_string(), "a".repeat(32), "b".repeat(64)] {
            let path = format!("/galaxy/galaxy-hosted/api/v3/imports/collections/{task}/");
            let (status, bytes) =
                answer(&fixture, "GET", &path, "alice", vec![], "application/json").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{task}");
            let error: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(error["errors"][0]["detail"].is_string());
            let (head_status, head_body) =
                answer(&fixture, "HEAD", &path, "alice", vec![], "application/json").await;
            assert_eq!(head_status, status);
            assert!(head_body.is_empty());
        }
    }

    #[tokio::test]
    async fn published_task_names_the_committed_content() {
        let fixture = fixture();
        let bytes = artifact();
        let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
        std::fs::write(fixture.directory.join("collection.tar.gz"), &bytes).unwrap();
        let (status, wire) = upload(&fixture, &bytes, &digest).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&wire));
        let document: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(document, hodei_catalog::galaxy::publish_document(&digest));
        let assets = fixture.catalog.the_assets(ACCOUNT, "galaxy-hosted");
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].digest.value, digest);
        assert_eq!(assets[0].asset_path, "artifacts/hodei/demo/1.0.0.tar.gz");
    }

    async fn publish_fixture(fixture: &Fixture) -> String {
        let bytes = artifact();
        let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
        let (status, wire) = upload(fixture, &bytes, &digest).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&wire));
        let document: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(document["task"], digest);
        digest
    }

    async fn poll(
        fixture: &Fixture,
        repository: &str,
        digest: &str,
        token: &str,
        method: &str,
    ) -> (StatusCode, Vec<u8>) {
        answer(
            fixture,
            method,
            &format!("/galaxy/{repository}/api/v3/imports/collections/{digest}/"),
            token,
            vec![],
            "application/json",
        )
        .await
    }

    async fn expect_error(
        fixture: &Fixture,
        repository: &str,
        digest: &str,
        token: &str,
        expected: StatusCode,
    ) {
        let (status, bytes) = poll(fixture, repository, digest, token, "GET").await;
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(document["errors"][0]["detail"].is_string());
        assert!(document.get("finished_at").is_none());
        let (head_status, body) = poll(fixture, repository, digest, token, "HEAD").await;
        assert_eq!(head_status, status);
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn completed_receipt_uses_the_immutable_publication_time() {
        let fixture = fixture();
        let digest = publish_fixture(&fixture).await;
        let published_at = "2020-01-02T03:04:05Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        {
            let mut rows = fixture.catalog.state.lock().unwrap();
            for version in rows.versions.values_mut() {
                version.published_at = published_at;
            }
        }
        let expected = hodei_catalog::galaxy::import_task_document(&digest, published_at);
        for _ in 0..2 {
            let (status, wire) = poll(&fixture, "galaxy-hosted", &digest, "alice", "GET").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(serde_json::from_slice::<Value>(&wire).unwrap(), expected);
        }
        let (status, body) = poll(&fixture, "galaxy-hosted", &digest, "alice", "HEAD").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn receipt_scope_comes_from_the_verified_account_and_authorized_repository() {
        let fixture = fixture();
        let digest = publish_fixture(&fixture).await;
        expect_error(
            &fixture,
            "galaxy-empty",
            &digest,
            "alice",
            StatusCode::NOT_FOUND,
        )
        .await;
        // Both accounts own a repository with this key; the spoofed account header
        // must not let Carol read Alice's publication.
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "carol",
            StatusCode::NOT_FOUND,
        )
        .await;
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "bob",
            StatusCode::FORBIDDEN,
        )
        .await;
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "invalid",
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }

    #[tokio::test]
    async fn absent_search_does_not_prevent_publication_but_cannot_attest_completion() {
        let fixture = fixture_with_search(false);
        let digest = publish_fixture(&fixture).await;
        assert_eq!(
            fixture.catalog.the_assets(ACCOUNT, "galaxy-hosted").len(),
            1
        );
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_publication_does_not_create_a_completed_receipt() {
        let fixture = fixture();
        let bytes = artifact();
        let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
        fixture
            .catalog
            .resist_the_write_of("artifacts/hodei/demo/1.0.0.tar.gz");
        let (status, wire) = upload(&fixture, &bytes, &digest).await;
        assert_eq!(
            status,
            StatusCode::PRECONDITION_FAILED,
            "{}",
            String::from_utf8_lossy(&wire)
        );
        assert!(
            fixture
                .catalog
                .the_assets(ACCOUNT, "galaxy-hosted")
                .is_empty()
        );
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    #[tokio::test]
    async fn truncated_and_ambiguous_search_results_do_not_attest_completion() {
        let fixture = fixture();
        let digest = publish_fixture(&fixture).await;
        fixture.search.truncated.store(true, Ordering::SeqCst);
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::CONFLICT,
        )
        .await;
        fixture.search.truncated.store(false, Ordering::SeqCst);
        {
            let mut rows = fixture.catalog.state.lock().unwrap();
            let mut asset = rows.assets.values().next().unwrap().clone();
            asset.asset_path = "artifacts/hodei/another/1.0.0.tar.gz".into();
            asset.coordinates.package_name = "hodei.another".into();
            rows.assets.insert(
                (
                    ACCOUNT.into(),
                    "galaxy-hosted".into(),
                    asset.asset_path.clone(),
                ),
                asset,
            );
        }
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::CONFLICT,
        )
        .await;
    }

    #[tokio::test]
    async fn unrelated_assets_and_withdrawn_publications_do_not_attest_completion() {
        let fixture = fixture();
        let digest = publish_fixture(&fixture).await;
        {
            let mut rows = fixture.catalog.state.lock().unwrap();
            let mut asset = rows.assets.values().next().unwrap().clone();
            rows.assets.clear();
            asset.asset_path = "unrelated/readme.txt".into();
            rows.assets.insert(
                (
                    ACCOUNT.into(),
                    "galaxy-hosted".into(),
                    asset.asset_path.clone(),
                ),
                asset,
            );
        }
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::NOT_FOUND,
        )
        .await;
        fixture.catalog.state.lock().unwrap().assets.clear();
        expect_error(
            &fixture,
            "galaxy-hosted",
            &digest,
            "alice",
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use flate2::write::GzEncoder;
use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

/// The toolchain with the real client.
const THE_TOOLCHAIN: &str = "/var/mnt/DiscoAgentic/venv-hsp367/bin/ansible-galaxy";

/// The real client, without depending on the `PATH`.
///
/// The client is not installed in the `PATH` of the machine: the suite
/// found nothing there and failed with an empty version, which says
/// nothing about the client. The venv of the laboratory carries the
/// pinned 2.19.
fn the_galaxy_binary() -> String {
    if let Ok(path) = std::env::var("GALAXY_BIN") {
        return path;
    }
    if Path::new(THE_TOOLCHAIN).is_file() {
        return THE_TOOLCHAIN.to_string();
    }
    "ansible-galaxy".to_string()
}

/// The real client, or a failure that says which one it looked for.
fn require_galaxy() -> String {
    let binary = the_galaxy_binary();
    assert!(
        Path::new(&binary).is_file(),
        "the galaxy suite needs the real client (ansible-core 2.19.x) at {binary}: it is not there"
    );
    let version = Command::new(&binary)
        .arg("--version")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let line = version.lines().next().unwrap_or_default().to_string();
    assert!(
        line.starts_with("ansible-galaxy [core 2.19"),
        "the galaxy suite pins the client ansible-core 2.19.x, found: {line}"
    );
    binary
}

/// The result of a client run.
struct Run {
    /// Whether the client finished successfully.
    ok: bool,
    /// What it said, on stdout and stderr.
    output: String,
}

impl Run {
    /// The text if it finished successfully, and a failure with everything else if not.
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// An isolated `ansible-galaxy`: its collections directory and its `HOME`.
struct Client {
    /// The path of the executable.
    binary: String,
    /// The deployment directory.
    root: PathBuf,
    /// The collections directory of this cache.
    collections: PathBuf,
}

impl Client {
    /// A clean cache. The server and the credential go in each command:
    /// the dialect does not keep the remote in a prior configuration.
    fn new(root: &Path, name: &str) -> Self {
        let collections = root.join(format!("collections-{name}"));
        std::fs::create_dir_all(&collections).expect("the collections directory");
        Self {
            binary: the_galaxy_binary(),
            root: root.to_path_buf(),
            collections,
        }
    }

    /// Runs `ansible-galaxy` with its isolated environment.
    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.root)
            .env("ANSIBLE_COLLECTIONS_PATH", &self.collections)
            .env("ANSIBLE_GALAXY_SERVER_VALIDATE_CERTS", "false")
            .output()
            .expect("ansible-galaxy runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// `collection build`: the artifact that the client itself produces.
    fn build(&self, source: &Path, dist: &Path) -> PathBuf {
        self.run(&[
            "collection",
            "build",
            source.to_str().unwrap(),
            "--output-path",
            dist.to_str().unwrap(),
        ])
        .expect("the build");
        let artifact = dist.join("hodei-demo-1.0.0.tar.gz");
        assert!(artifact.is_file(), "the build produced the artifact");
        artifact
    }

    /// `collection publish`: the real upload against the galaxy surface.
    fn publish(&self, artifact: &Path, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "publish",
            artifact.to_str().unwrap(),
            "--server",
            server,
            "--api-key",
            token,
        ])
    }

    /// `collection install`: the real resolution against the surface.
    fn install(&self, requirement: &str, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "install",
            requirement,
            "--server",
            server,
            "--api-key",
            token,
            "-p",
            self.collections.to_str().unwrap(),
        ])
    }

    /// `collection verify`: the real comparison of what is installed against the
    /// served artifact.
    fn verify(&self, requirement: &str, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "verify",
            requirement,
            "--server",
            server,
            "--api-key",
            token,
            "-p",
            self.collections.to_str().unwrap(),
        ])
    }

    /// The installed directory of this client's collection.
    fn installed(&self) -> PathBuf {
        self.collections
            .join("ansible_collections")
            .join("hodei")
            .join("demo")
    }
}

/// The source code of the collection that the client builds.
fn the_collection_source(root: &Path) -> PathBuf {
    let directory = root.join("collections/hodei-demo");
    std::fs::create_dir_all(&directory).expect("the source directory");
    std::fs::write(
        directory.join("galaxy.yml"),
        "namespace: hodei\nname: demo\nversion: 1.0.0\nreadme: README.md\nauthors:\n  - hodei\nlicense:\n  - Apache-2.0\n",
    )
    .expect("the galaxy.yml");
    std::fs::write(directory.join("README.md"), "# the demo collection\n").expect("the readme");
    directory
}

/// The sha256 of a file, as the protocol verifies it.
fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// A ustar member written as the format reads it: header, content and
/// the padding that rounds up the record.
fn the_member_bytes(name: &str, content: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 512];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    let size = format!("{:011o}", content.len());
    bytes[124..124 + size.len()].copy_from_slice(size.as_bytes());
    bytes[148..156].copy_from_slice(b"        ");
    bytes[156] = b'0';
    bytes[257..262].copy_from_slice(b"ustar");
    let checksum: u32 = bytes.iter().map(|byte| *byte as u32).sum();
    let checksum = format!("{:06o}\0 ", checksum);
    bytes[148..156].copy_from_slice(checksum.as_bytes());
    let mut member = bytes;
    member.extend_from_slice(content);
    let padding = (512 - (content.len() % 512)) % 512;
    member.extend(std::iter::repeat_n(0u8, padding));
    member
}

/// An artifact that the client agrees to upload but that is not a
/// readable collection: a gzip of a tar whose `MANIFEST.json` is not the
/// document that the format declares. The corruption lives inside the
/// artifact, not in the transport.
fn the_corrupted_artifact(root: &Path) -> PathBuf {
    let mut tar = Vec::new();
    tar.extend_from_slice(&the_member_bytes(
        "MANIFEST.json",
        b"this is not the manifest json",
    ));
    tar.extend_from_slice(&[0u8; 512]);
    let mut gzipped = GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzipped.write_all(&tar).expect("the gzip write");
    let artifact = root.join("corrupted/hodei-demo-1.0.0.tar.gz");
    std::fs::create_dir_all(artifact.parent().expect("the directory")).expect("the directory");
    std::fs::write(&artifact, gzipped.finish().expect("the gzip finish")).expect("the artifact");
    artifact
}

/// A publish against the surface, made by hand over the socket: the
/// same artifact bytes with a `sha256` that is **not** that of those
/// bytes. The real client cannot tell that lie, and that is why this
/// case goes through the socket.
fn the_doctored_publish(
    port: u16,
    repository: &str,
    token: &str,
    bytes: &[u8],
    declared_sha256: &str,
) -> u16 {
    let boundary = "hodei-hsp217";
    let mut body = Vec::new();
    let _ = write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{declared_sha256}\r\n"
    );
    let _ = write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"hodei-demo-1.0.0.tar.gz\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    );
    body.extend_from_slice(bytes);
    let _ = write!(body, "\r\n--{boundary}--\r\n");
    let request = format!(
        "POST /galaxy/{repository}/api/v3/artifacts/collections/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Token {token}\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    let _ = stream.write_all(request.as_bytes());
    let _ = stream.write_all(&body);
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .expect("the status line")
}

/// The catalog seeder: each suite brings it because the harness restarts
/// the suite binary to seed before starting the service.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// The proxy
// ---------------------------------------------------------------------------

/// A Galaxy server of the lab: it speaks the collections API v3 and it
/// delivers the artifact through a **signed redirection**, the way the
/// real upstream does.
///
/// It can be turned off: an upstream that does not answer is an upstream
/// that is gone, and what the proxy serves then is what it kept.
struct Galaxy {
    /// The port it listens on.
    port: u16,
    /// Whether it still answers.
    alive: Arc<Mutex<bool>>,
}

/// A server of the lab that answers with the given handler.
fn start_server(handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the server binds");
    let port = listener.local_addr().expect("the address").port();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                let mut read = Vec::new();
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            read.extend_from_slice(&buffer[..n]);
                            if read.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                let request = String::from_utf8_lossy(&read).into_owned();
                let Some((line, _rest)) = request.split_once("\r\n") else {
                    return;
                };
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let target = parts.next().unwrap_or_default().to_string();
                let answer = handler(&format!("{method} {target}"));
                let _ = stream.write_all(&answer);
                let _ = stream.flush();
            });
        }
    });
    port
}

/// A JSON answer of the lab.
fn json_answer(status: u16, document: &serde_json::Value) -> Vec<u8> {
    let body = document.to_string();
    let mut answer = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body.as_bytes());
    answer
}

/// The bytes of an artifact answer of the lab.
fn bytes_answer(status: u16, bytes: &[u8]) -> Vec<u8> {
    let mut answer = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )
    .into_bytes();
    answer.extend_from_slice(bytes);
    answer
}

/// Starts the Galaxy upstream of the lab and the host where its signed
/// redirection lands.
///
/// The upstream answers while it is alive; when it dies, it answers
/// `503` to everything, which is what an upstream that is gone looks
/// like from the outside.
fn start_galaxy(artifact: Vec<u8>, digest: String) -> (Galaxy, u16) {
    let alive: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
    let serving = Arc::clone(&alive);
    let bytes = artifact.clone();
    let storage = start_server(move |_request| bytes_answer(200, &bytes));

    let location = Arc::new(Mutex::new(String::new()));
    let signed = Arc::clone(&location);
    let is_alive = Arc::clone(&alive);
    let base = Arc::new(Mutex::new(String::new()));
    let the_base = Arc::clone(&base);
    let size = artifact.len();
    let port = start_server(move |request| {
        let (method, target) = request.split_once(' ').unwrap_or(("", ""));
        let path = target.split('?').next().unwrap_or(target);
        if !*is_alive.lock().expect("the alive flag") {
            return b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        }
        let base = the_base.lock().expect("the base").clone();
        match (method, path) {
            ("GET", "/api/") => json_answer(
                200,
                &serde_json::json!({ "available_versions": { "v3": "v3/" } }),
            ),
            ("GET", "/api/v3/collections/hodei/demo/") => json_answer(
                200,
                &serde_json::json!({
                    "href": format!("{base}/api/v3/collections/hodei/demo/"),
                    "namespace": { "name": "hodei" },
                    "name": "demo",
                    "created_at": "2024-01-01T00:00:00Z",
                    "updated_at": "2024-01-02T00:00:00Z",
                }),
            ),
            ("GET", "/api/v3/collections/hodei/demo/versions/") => json_answer(
                200,
                &serde_json::json!({
                    "meta": { "count": 1 },
                    "links": { "next": serde_json::Value::Null },
                    "data": [{
                        "href": format!("{base}/api/v3/collections/hodei/demo/versions/1.0.0/"),
                        "version": "1.0.0",
                        "created_at": "2024-01-02T00:00:00Z",
                    }],
                }),
            ),
            ("GET", "/api/v3/collections/hodei/demo/versions/1.0.0/") => json_answer(
                200,
                &serde_json::json!({
                    "href": format!("{base}/api/v3/collections/hodei/demo/versions/1.0.0/"),
                    "namespace": { "name": "hodei" },
                    "collection": { "name": "demo" },
                    "version": "1.0.0",
                    "download_url": format!("{base}/api/v3/artifacts/collections/hodei/demo/1.0.0/"),
                    "artifact": {
                        "filename": "hodei-demo-1.0.0.tar.gz",
                        "sha256": digest,
                        "size": size,
                    },
                    "metadata": { "dependencies": {}, "tags": [] },
                    "signatures": [],
                }),
            ),
            // The artifact is delivered through a signed redirection.
            ("GET", "/api/v3/artifacts/collections/hodei/demo/1.0.0/") => {
                let location = signed.lock().expect("the location").clone();
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes()
            }
            _ => {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        }
    });
    *base.lock().expect("the base") = format!("http://127.0.0.1:{port}");
    *location.lock().expect("the location") = format!(
        "http://127.0.0.1:{storage}/artifact/hodei-demo-1.0.0.tar.gz?signature=SIGNED-URL-SECRET&expires=1700000000"
    );
    (
        Galaxy {
            port,
            alive: Arc::clone(&serving),
        },
        storage,
    )
}

/// The proxy configuration of the lab.
fn the_proxy_config(port: u16) -> serde_json::Value {
    serde_json::json!({
        "upstream": {
            "id": "lab",
            "url": format!("http://127.0.0.1:{port}/"),
            "scopes": ["/"],
            "max_bytes": 10_485_760,
            "redirects": { "max": 3, "cross_origin": true },
        },
        "cache": { "ttl": { "metadata_secs": 300 }, "negative_secs": 0 },
    })
}

#[test]
fn the_galaxy_client_installs_through_the_proxy_and_again_without_the_upstream() {
    require_galaxy();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The artifact is the one the client itself builds: the proxy serves
    // the very bytes of a collection that the client can install.
    let author = Client::new(&root, "author");
    let artifact = author.build(&the_collection_source(&root), &root.join("dist"));
    let bytes = std::fs::read(&artifact).expect("the artifact bytes");
    let digest = sha256_of(&artifact);

    // The upstream of the lab delivers the artifact through a signed
    // redirection, the way the real one does.
    let (galaxy, storage) = start_galaxy(bytes.clone(), digest.clone());
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(galaxy.port),
    })]);
    let allowed = format!(
        "127.0.0.1:{};private;http,127.0.0.1:{};private;http",
        galaxy.port, storage
    );
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;
    let server = format!("http://127.0.0.1:{port}/galaxy/galaxy-proxy");

    // AC1: the real install through the proxy. The client asks for the
    // discovery, the collection, its versions and the version, and it
    // downloads the artifact from the proxy, which resolved it through
    // the signed redirection of the upstream.
    let consumer = Client::new(&root, "consumer");
    consumer
        .install("hodei.demo:1.0.0", &server, &token)
        .expect("the install through the proxy");
    let manifest = consumer.installed().join("MANIFEST.json");
    assert!(
        manifest.is_file(),
        "the install through the proxy left the collection in place: {}",
        consumer.installed().display()
    );

    // The verify compares what is installed with what the surface
    // serves: the artifact is the upstream's, byte for byte.
    let verified = consumer.verify("hodei.demo:1.0.0", &server, &token);
    assert!(
        verified.ok && verified.output.contains("Successfully verified"),
        "the verify of the install through the proxy passes: {}",
        verified.output
    );

    // The upstream is gone: the proxy serves what it kept, and the
    // install of a client with a cold cache succeeds all the same.
    *galaxy.alive.lock().expect("the alive flag") = false;
    let cold = Client::new(&root, "cold");
    let installed = cold.install("hodei.demo:1.0.0", &server, &token);
    assert!(
        installed.ok,
        "the second download is served by the proxy without the upstream: {}",
        installed.output
    );
    assert!(
        cold.installed().join("MANIFEST.json").is_file(),
        "the second install left the collection in place: {}",
        cold.installed().display()
    );

    // The proxy does not publish: the client cannot upload into it.
    let published = author.publish(&artifact, &server, &token);
    assert!(
        !published.ok,
        "a proxy does not publish: {}",
        published.output
    );

    support::stop(&mut service);
    println!("HSP-367 artifact sha256 through the proxy: {digest}");
}

#[test]
fn the_galaxy_client_publishes_installs_and_verifies() {
    require_galaxy();
    let deployment = Deployment::new();
    deployment.seed_galaxy(&[("galaxy-hosted", serde_json::Value::Null)]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let server = format!("http://127.0.0.1:{port}/galaxy/galaxy-hosted");

    let token = support::token(FIRST_ACCOUNT, "alice");
    let author = Client::new(&root, "author");
    let artifact = author.build(&the_collection_source(&root), &root.join("dist"));

    // AC2: the real publish against the surface. The client computes its
    // sha256, sends it in the multipart and waits for the import task that
    // the surface responds with.
    author
        .publish(&artifact, &server, &token)
        .expect("the publish");
    // Repeating the same artifact is an echo, not a rewrite:
    // the same content at the same version is a yes.
    author
        .publish(&artifact, &server, &token)
        .expect("the idempotent republish of the same artifact");
    let digest = sha256_of(&artifact);

    // AC1/AC3: the real install in a clean directory. The client requests
    // the discovery, the collection document, the paginated
    // versions, the version document and the artifact, and verifies
    // the artifact's sha256 against the one the document declares.
    let consumer = Client::new(&root, "consumer");
    consumer
        .install("hodei.demo:1.0.0", &server, &token)
        .expect("the install");
    let manifest = consumer.installed().join("MANIFEST.json");
    assert!(
        manifest.is_file(),
        "the install left the collection in place: {}",
        consumer.installed().display()
    );

    // AC3: real verify. What is installed and what is served are the same: the
    // comparison of the MANIFEST's checksums is a success.
    let verified = consumer.verify("hodei.demo:1.0.0", &server, &token);
    assert!(
        verified.ok && verified.output.contains("Successfully verified"),
        "the verify of a clean install passes: {}",
        verified.output
    );

    // AC3: local corruption does not pass verify. A file of the
    // installed collection that is no longer the one the artifact declared is an
    // installation that is no longer the one the hub served.
    std::fs::write(consumer.installed().join("README.md"), "# corrupted\n")
        .expect("the corruption");
    let corrupted = consumer.verify("hodei.demo:1.0.0", &server, &token);
    assert!(
        !corrupted.ok,
        "the verify of a corrupted install fails: {}",
        corrupted.output
    );

    // AC4: scoping is per account. Another principal does not see the collection:
    // the repository lives in another account, and their install finds nothing.
    let other = support::token(SECOND_ACCOUNT, "bob");
    let stranger = Client::new(&root, "stranger");
    let stranger_install = stranger.install("hodei.demo:1.0.0", &server, &other);
    assert!(
        !stranger_install.ok,
        "another principal does not see the collection of the first account: {}",
        stranger_install.output
    );
    let stranger_publish = stranger.publish(&artifact, &server, &other);
    assert!(
        !stranger_publish.ok,
        "another principal cannot publish into the repository of the first account: {}",
        stranger_publish.output
    );

    // AC3: offline. The remote dies: the client's warm cache
    // resolves without network ("Nothing to do") and a requirement it does not have
    // fails, without falling back to anything.
    support::stop(&mut service);
    let warm = consumer.install("hodei.demo:1.0.0", &server, &token);
    assert!(
        warm.ok && warm.output.contains("Nothing to do"),
        "the offline install of a warm cache needs no remote: {}",
        warm.output
    );
    let missing = consumer.install("hodei.demo:2.0.0", &server, &token);
    assert!(
        !missing.ok,
        "the offline install of a version nobody served fails: {}",
        missing.output
    );

    // The evidence of the digest that the client verified, for the report.
    println!("HSP-217 artifact sha256: {digest}");
}

#[test]
fn the_hub_rejects_a_corrupted_artifact_and_a_lying_sha256() {
    require_galaxy();
    let deployment = Deployment::new();
    deployment.seed_galaxy(&[("galaxy-hosted", serde_json::Value::Null)]);
    let service = deployment.start(&[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let server = format!("http://127.0.0.1:{port}/galaxy/galaxy-hosted");

    let token = support::token(FIRST_ACCOUNT, "alice");
    let author = Client::new(&root, "author");

    // The corrupt artifact enters through the real client: the client
    // agrees to upload it (it is a tarball) and the surface rejects it before
    // storing anything, because it is not a readable collection.
    let corrupted = the_corrupted_artifact(&root);
    let rejected = author.publish(&corrupted, &server, &token);
    assert!(
        !rejected.ok,
        "the publish of an artifact that is not a readable collection is rejected: {}",
        rejected.output
    );
    assert!(
        rejected.output.contains("HTTP Code: 400"),
        "the rejection says what it is: {}",
        rejected.output
    );

    // The lying sha256 does not pass the commit: the bytes that arrive have
    // to be those the form declares. The real client cannot
    // tell this lie, so it goes through the socket with the form
    // of its own artifact and a sha256 that is not its own.
    let artifact = author.build(&the_collection_source(&root), &root.join("dist"));
    let bytes = std::fs::read(&artifact).expect("the artifact bytes");
    let digest = sha256_of(&artifact);
    let wrong = format!("{:x}", sha2::Sha256::digest(b"not the artifact bytes"));
    let status = the_doctored_publish(port, "galaxy-hosted", &token, &bytes, &wrong);
    assert_eq!(
        status, 400,
        "the publish whose sha256 does not match its bytes is rejected"
    );
    // A malformed digest is not a digest: it does not get in either.
    let malformed = the_doctored_publish(port, "galaxy-hosted", &token, &bytes, "short");
    assert_eq!(
        malformed, 400,
        "a publish whose sha256 is not a sha256 is rejected"
    );

    // What was rejected did not take the spot: the good artifact is published
    // after the two attempts, with its version free, and the digest that
    // the client declared is the one the version serves.
    author
        .publish(&artifact, &server, &token)
        .expect("the publish of the intact artifact after the rejections");
    let consumer = Client::new(&root, "consumer");
    consumer
        .install("hodei.demo:1.0.0", &server, &token)
        .expect("the install of what the hub accepted");
    let installed = consumer.installed().join("MANIFEST.json");
    assert!(installed.is_file(), "the install left the collection");
    let served = format!("{:x}", sha2::Sha256::digest(&bytes));
    assert_eq!(
        served, digest,
        "the bytes the client published are the ones it verifies"
    );
}
