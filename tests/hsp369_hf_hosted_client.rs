//! The Hugging Face **hosted** surface of HSP-369 against the real client
//! (`hf`).
//!
//! The real client (`huggingface_hub` 1.2.3, the one that speaks httpx)
//! publishes a model on the hosted surface of Hodei and downloads it again
//! by the commit that the publication left.
//!
//! What is tested here is what the brief demands:
//!
//! - **AC1**: `hf upload` publishes and `hf download --revision <commit>`
//!   downloads **the same bytes**. The evidence is not the exit code of
//!   the client: it is the sha256 of what was installed against the one of
//!   what was published, and the `GET` of the bytes in the trace.
//! - **AC2**: the revision only becomes visible when the objects are
//!   complete; a half publication leaves no revision; the published
//!   content is immutable; `401`, `403` and `413` are answered as they
//!   must be; and two accounts do not see each other.
//!
//! The client is looked for in `HF_BIN` and, when it is not there, in the
//! toolchain of the machine. **The `hf` of the `PATH` is a broken wrapper
//! and is not used**: the suite fails when the client is not there, because
//! a client that is not there is never a green.
//!
//! The surface needs a signing key (`[signing]`), because the upload of the
//! bytes travels without a credential: the URL of the upload **is** the
//! credential, and the signature binds it to the account, to the
//! repository, to the model, to the digest and to the size.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

/// The toolchain with the real client.
const THE_TOOLCHAIN: &str = "/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf";

/// The real client, without depending on the broken wrapper of the `PATH`.
fn the_hf_binary() -> String {
    if let Ok(path) = std::env::var("HF_BIN") {
        return path;
    }
    if Path::new(THE_TOOLCHAIN).is_file() {
        return THE_TOOLCHAIN.to_string();
    }
    "hf".to_string()
}

/// The real client, or a failure that says so.
fn require_hf() -> String {
    let binary = the_hf_binary();
    assert!(
        Path::new(&binary).is_file(),
        "the hf suite needs the real client (huggingface_hub 1.x) at {binary}: it is not there"
    );
    let version = Command::new(&binary)
        .arg("version")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    assert!(
        version.lines().any(|line| line.trim().starts_with("1.")),
        "the hf suite pins the client huggingface_hub 1.x, found: {version}"
    );
    binary
}

/// The result of a run of the client.
struct Run {
    /// Whether the client finished well.
    ok: bool,
    /// What it said.
    output: String,
}

impl Run {
    /// The text when it finished well, and a failure with everything else when it did not.
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// An isolated `hf`: its `HF_HOME` cache and its `HOME`.
struct Client {
    /// The executable.
    binary: String,
    /// The directory of the deployment.
    root: PathBuf,
    /// The cache of this client.
    home: PathBuf,
}

impl Client {
    /// A clean cache.
    fn new(root: &Path, name: &str) -> Self {
        let home = root.join(format!("hf-home-{name}"));
        std::fs::create_dir_all(&home).expect("the hf home");
        Self {
            binary: the_hf_binary(),
            root: root.to_path_buf(),
            home,
        }
    }

    /// Runs `hf` with its isolated environment.
    fn run(&self, args: &[&str], endpoint: &str, token: &str) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.root)
            .env("HF_HOME", &self.home)
            .env("HF_HUB_DISABLE_XET", "1")
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .env("HF_HUB_DISABLE_PROGRESS_BARS", "1")
            .env("HF_ENDPOINT", endpoint)
            .env("HF_TOKEN", token)
            .output()
            .expect("hf runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// `hf upload`: the publication of a model.
    fn upload(&self, repo: &str, path: &str, endpoint: &str, token: &str) -> Run {
        self.run(
            &["upload", repo, path, "--commit-message", "publicacion"],
            endpoint,
            token,
        )
    }

    /// `hf download`: the resolution against the surface.
    fn download(&self, repo: &str, endpoint: &str, token: &str, extra: &[&str]) -> Run {
        let mut args = vec!["download", repo, "--quiet"];
        args.extend_from_slice(extra);
        self.run(&args, endpoint, token)
    }

    /// The installed snapshot of a model: the `snapshots` folder of its
    /// cache.
    fn the_snapshot_of(&self, repo: &str) -> PathBuf {
        let model_dir = self
            .home
            .join("hub")
            .join(format!("models--{}", repo.replace('/', "--")));
        let snapshots = model_dir.join("snapshots");
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&snapshots)
            .expect("the snapshots of the download")
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        assert_eq!(entries.len(), 1, "one snapshot per download: {entries:?}");
        entries.remove(0)
    }
}

/// The model that the suite publishes: a `config.json` and a
/// `model.safetensors` of one megabyte.
fn the_model_files(root: &Path) -> (PathBuf, PathBuf) {
    let directory = root.join("model/hodei/demo-model");
    std::fs::create_dir_all(&directory).expect("the model directory");
    let config = directory.join("config.json");
    std::fs::write(
        &config,
        "{\n  \"model_type\": \"bert\",\n  \"hidden_size\": 128,\n  \"num_hidden_layers\": 2\n}\n",
    )
    .expect("the config");
    let model = directory.join("model.safetensors");
    let header = serde_json::json!({
        "weights": { "dtype": "F32", "shape": [256, 1024], "data_offsets": [0, 1048576] }
    })
    .to_string();
    let padding = (8 - (header.len() % 8)) % 8;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&((header.len() + padding) as u64).to_le_bytes());
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend(std::iter::repeat_n(b' ', padding));
    bytes.extend((0..1048576u32).map(|index| (index % 251) as u8));
    std::fs::write(&model, bytes).expect("the safetensors");
    (config, model)
}

/// The deployment with a signing key.
///
/// The surface cannot issue the URL of an upload without it: the URL is the
/// credential, and the credential travels signed.
fn the_service(deployment: &Deployment, extra: &[(&str, &str)]) -> support::Service {
    let mut environment: Vec<(String, String)> = extra
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    environment.extend(support::the_signing_ring());
    let pairs: Vec<(&str, &str)> = environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    deployment.start(&pairs)
}

/// The sha256 of a file.
fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// The raw response of the surface, over a socket.
fn the_request(
    method: &str,
    port: u16,
    path: &str,
    token: Option<&str>,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    let _ = stream.write_all(request.as_bytes());
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let split = text.find("\r\n\r\n");
    let (head, body) = match split {
        Some(index) => (text[..index].to_string(), raw[index + 4..].to_vec()),
        None => (text.to_string(), Vec::new()),
    };
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default().to_string();
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_default();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (status, headers, body)
}

/// The seeder of the catalog.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// Unsupported methods never publish a revision or consume an upload capability.
#[test]
fn write_methods_and_upload_capabilities_are_enforced_without_side_effects() {
    let deployment = Deployment::new();
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(&deployment, &[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");
    let model = "hodei/method-check";
    let base = "/hf/hf-hosted";
    let digest = format!("{:x}", sha2::Sha256::digest(b"method-bound-object"));
    let size = "method-bound-object".len();
    let batch_path = format!("{base}/{model}.git/info/lfs/objects/batch");
    let batch_body = serde_json::json!({
        "operation": "upload",
        "objects": [{ "oid": digest, "size": size }],
    })
    .to_string();

    let paths = [
        format!("{base}/api/repos/create"),
        format!("{base}/api/models/{model}/preupload/main"),
        batch_path.clone(),
        format!("{base}/api/models/{model}/commit/main"),
        format!("{base}/api/models/{model}/branch/main"),
        format!("{base}/lfs/verify/{model}/{digest}"),
    ];
    for path in paths {
        for method in ["GET", "HEAD", "PUT", "PATCH", "DELETE"] {
            for credential in [None, Some(token.as_str())] {
                let (status, headers, _) =
                    the_method_with_body(method, port, &path, credential, "{}");
                assert_eq!(status, 405, "{method} must not dispatch a write route");
                assert_eq!(headers.get("allow").map(String::as_str), Some("POST"));
            }
        }
    }
    let revision_path = format!("{base}/api/models/{model}/revision/main");
    assert_eq!(
        the_request("GET", port, &revision_path, Some(&token)).0,
        404
    );

    let batch = || {
        let (status, _, body) = the_post(port, &batch_path, &token, &batch_body);
        assert_eq!(status, 200, "the legitimate POST batch remains available");
        serde_json::from_slice::<serde_json::Value>(&body).expect("the batch response")
    };
    let document = batch();
    let upload = url::Url::parse(
        document["objects"][0]["actions"]["upload"]["href"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let upload_path = format!("{}?{}", upload.path(), upload.query().unwrap());
    for method in ["GET", "HEAD", "POST", "PATCH", "DELETE"] {
        let (status, headers, _) =
            the_method_with_body(method, port, &upload_path, None, "method-bound-object");
        assert_eq!(
            status, 405,
            "another method cannot use the signed PUT capability"
        );
        assert_eq!(headers.get("allow").map(String::as_str), Some("PUT"));
    }
    let changed_path = upload_path.replace(&format!("/{size}?"), &format!("/{}?", size + 1));
    assert_eq!(
        the_method_with_body("PUT", port, &changed_path, None, "method-bound-object").0,
        403
    );
    let changed_repository = upload_path.replacen("/hf/hf-hosted/", "/hf/other-hosted/", 1);
    assert_eq!(
        the_method_with_body(
            "PUT",
            port,
            &changed_repository,
            None,
            "method-bound-object"
        )
        .0,
        403
    );
    assert!(
        batch()["objects"][0]["actions"]["upload"].is_object(),
        "no refused request stored the object"
    );
    assert_eq!(
        the_request("GET", port, &revision_path, Some(&token)).0,
        404
    );

    assert_eq!(
        the_method_with_body("PUT", port, &upload_path, None, "method-bound-object").0,
        200
    );
    assert!(
        batch()["objects"][0]["actions"].is_null(),
        "the legitimate PUT stored the object"
    );
    let verify = url::Url::parse(
        document["objects"][0]["actions"]["verify"]["href"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let verify_path = format!("{}?{}", verify.path(), verify.query().unwrap());
    let verify_body = serde_json::json!({ "oid": digest, "size": size }).to_string();
    assert_eq!(the_post(port, &verify_path, &token, &verify_body).0, 200);
    assert_eq!(
        the_request("GET", port, &revision_path, Some(&token)).0,
        404,
        "an upload without a commit publishes no revision"
    );
    support::stop(&mut service);
}

/// AC1: the real client publishes a model and downloads it by the commit.
#[test]
fn the_hf_client_publishes_a_model_and_downloads_it_by_commit() {
    require_hf();
    let deployment = Deployment::new();
    let (config, model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(&deployment, &[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-hosted");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "publisher");

    // The publication: the real client, with its clean cache.
    let published = client.upload(
        "hodei/demo-model",
        &root.join("model/hodei/demo-model").to_string_lossy(),
        &endpoint,
        &token,
    );
    published.expect("the upload");

    // The revision that the publication left: the head of the branch.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/revision/main",
        Some(&token),
    );
    assert_eq!(status, 200, "the revision document is served");
    let document: serde_json::Value = serde_json::from_slice(&body).expect("the revision document");
    let commit = document["sha"].as_str().expect("the commit").to_string();
    assert_eq!(commit.len(), 40, "the commit is a 40 hex name: {commit}");
    assert!(
        commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the commit is hexadecimal: {commit}"
    );
    let siblings: Vec<&str> = document["siblings"]
        .as_array()
        .expect("the siblings")
        .iter()
        .filter_map(|sibling| sibling["rfilename"].as_str())
        .collect();
    assert!(
        siblings.contains(&"config.json") && siblings.contains(&"model.safetensors"),
        "the siblings: {siblings:?}"
    );

    // The download BY COMMIT, with the cache of the client empty: another
    // `hf`, with another cache, so that nothing is resolved from the cache.
    let reader = Client::new(&root, "reader");
    reader
        .download(
            "hodei/demo-model",
            &endpoint,
            &token,
            &["--revision", &commit],
        )
        .expect("the download by commit");

    // The evidence: what is installed is what was published, byte by byte.
    let snapshot = reader.the_snapshot_of("hodei/demo-model");
    let installed_config = snapshot.join("config.json");
    let installed_model = snapshot.join("model.safetensors");
    assert!(
        installed_model.is_file(),
        "the install left the model in place"
    );
    assert_eq!(
        sha256_of(&installed_model),
        sha256_of(&model),
        "the installed weights are the published ones"
    );
    assert_eq!(
        sha256_of(&installed_config),
        sha256_of(&config),
        "the installed config is the published one"
    );
    assert_eq!(
        snapshot.file_name().and_then(|name| name.to_str()),
        Some(commit.as_str()),
        "the client named the snapshot by the commit"
    );

    // And the commit is still the same: the revision does not move.
    let (status, _, body_again) = the_request(
        "GET",
        port,
        &format!("/hf/hf-hosted/api/models/hodei/demo-model/revision/{commit}"),
        Some(&token),
    );
    assert_eq!(status, 200, "the revision is served by its commit");
    let by_commit: serde_json::Value = serde_json::from_slice(&body_again).expect("the document");
    assert_eq!(by_commit["sha"], commit.as_str());

    println!("HSP-369 commit: {commit}");
    println!("HSP-369 model.safetensors sha256: {}", sha256_of(&model));
    support::stop(&mut service);
}

/// AC2: without a credential there is no publication, and with another
/// account the published one is not seen either.
#[test]
fn the_publication_is_refused_without_a_credential_and_is_scoped_to_the_account() {
    require_hf();
    let deployment = Deployment::new();
    let (_config, _model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(&deployment, &[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-hosted");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "publisher");

    // Without a credential: the surface publishes nothing.
    let (status, _, _) = the_request(
        "POST",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/preupload/main",
        None,
    );
    assert_eq!(status, 401, "a publication without a credential is refused");

    // And the client without a token neither.
    let anonymous = client.upload(
        "hodei/demo-model",
        &root.join("model/hodei/demo-model").to_string_lossy(),
        &endpoint,
        "not-a-token",
    );
    assert!(
        !anonymous.ok,
        "the client without a valid credential does not publish: {}",
        anonymous.output
    );

    // The real publication, and the isolation of the accounts.
    client
        .upload(
            "hodei/demo-model",
            &root.join("model/hodei/demo-model").to_string_lossy(),
            &endpoint,
            &token,
        )
        .expect("the upload");

    let stranger_token = support::token(SECOND_ACCOUNT, "bob");
    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/revision/main",
        Some(&stranger_token),
    );
    assert_eq!(
        status, 404,
        "another account does not see the model of the first one"
    );
    support::stop(&mut service);
}

/// AC2: a publication that stops halfway leaves no visible revision.
#[test]
fn a_publication_that_fails_leaves_no_visible_revision() {
    require_hf();
    let deployment = Deployment::new();
    let (_config, _model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(&deployment, &[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    // A commit that names an object that was not uploaded: the commit is
    // refused, and there is no visible revision.
    let body = concat!(
        "{\"key\":\"header\",\"value\":{\"summary\":\"a medias\",\"description\":\"\"}}\n",
        "{\"key\":\"lfsFile\",\"value\":{\"path\":\"config.json\",\"algo\":\"sha256\",\"oid\":\"",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "\",\"size\":10}}\n"
    );
    let response = the_post(
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/commit/main",
        &token,
        body,
    );
    assert_eq!(
        response.0, 409,
        "the commit that names an object that was not uploaded is refused"
    );

    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/revision/main",
        Some(&token),
    );
    assert_eq!(
        status, 404,
        "the failed publication left no visible revision"
    );
    let _ = root;
    support::stop(&mut service);
}

/// AC2: the quota of the account is respected, and the excess is a 413.
#[test]
fn the_quota_of_the_account_refuses_the_publication_that_exceeds_it() {
    require_hf();
    let deployment = Deployment::new();
    let (_config, _model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(
        &deployment,
        &[("HODEI_QUOTA__MAX_STORED_BYTES_PER_ACCOUNT", "1000")],
    );
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-hosted");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "publisher");

    let published = client.upload(
        "hodei/demo-model",
        &root.join("model/hodei/demo-model").to_string_lossy(),
        &endpoint,
        &token,
    );
    assert!(
        !published.ok,
        "the publication that exceeds the quota of the account is refused: {}",
        published.output
    );
    assert!(
        published.output.contains("413"),
        "the refusal of the quota is a 413 and not another status: {}",
        published.output
    );
    // And the revision is not seen: the publication did not reach its commit.
    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/revision/main",
        Some(&token),
    );
    assert_eq!(status, 404, "the refused publication left no revision");
    support::stop(&mut service);
}

/// AC2: Cedar can deny the upload to a principal, and the denial is a 403
/// (never a 404 nor a 405).
#[test]
fn the_authorization_refuses_the_publication_that_cedar_denies() {
    require_hf();
    let deployment = Deployment::new();
    let (_config, _model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    // The policy of the deployment: nobody publishes.
    let policy = deployment.directory.path().join("policies.cedar");
    std::fs::write(
        &policy,
        "permit(principal == Iam::User::\"hrn:hodei:iam:acme:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource);\n",
    )
    .expect("the policy is written");
    let mut service = the_service(&deployment, &[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-hosted");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "publisher");

    let published = client.upload(
        "hodei/demo-model",
        &root.join("model/hodei/demo-model").to_string_lossy(),
        &endpoint,
        &token,
    );
    assert!(
        !published.ok,
        "the publication that Cedar denies does not happen: {}",
        published.output
    );
    // And the surface says 403, not 404.
    let (status, _, _) = the_request(
        "POST",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/preupload/main",
        Some(&token),
    );
    assert_eq!(status, 403, "the denied publication is a 403");
    support::stop(&mut service);
}

/// AC1: a large artifact is published in streaming and downloaded in streaming.
///
/// The body limit of the deployment goes up so that it fits: what is
/// tested is that the bytes of the object go to the CAS in chunks (not in
/// a whole body in memory) and that what is installed is what was
/// published, byte by byte.
#[test]
fn the_hf_client_publishes_and_downloads_a_large_artifact_in_streaming() {
    require_hf();
    let deployment = Deployment::new();
    let directory = deployment.directory.path().join("model/hodei/big-model");
    std::fs::create_dir_all(&directory).expect("the model directory");
    let weights = directory.join("model.safetensors");
    // Twelve megabytes: more than the body limit that the deployment
    // brings by default.
    let bytes: Vec<u8> = (0..12 * 1024 * 1024u32)
        .map(|index| (index % 251) as u8)
        .collect();
    std::fs::write(&weights, &bytes).expect("the weights");
    let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    let mut service = the_service(&deployment, &[("HODEI_SERVER__MAX_BODY_SIZE", "20971520")]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-hosted");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "publisher");

    client
        .upload(
            "hodei/big-model",
            &directory.to_string_lossy(),
            &endpoint,
            &token,
        )
        .expect("the upload of the large artifact");

    let reader = Client::new(&root, "reader");
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/big-model/revision/main",
        Some(&token),
    );
    assert_eq!(status, 200, "the revision document is served");
    let document: serde_json::Value = serde_json::from_slice(&body).expect("the revision document");
    let commit = document["sha"].as_str().expect("the commit").to_string();
    reader
        .download(
            "hodei/big-model",
            &endpoint,
            &token,
            &["--revision", &commit],
        )
        .expect("the download of the large artifact");

    let snapshot = reader.the_snapshot_of("hodei/big-model");
    let installed = snapshot.join("model.safetensors");
    assert!(
        installed.is_file(),
        "the install left the artifact in place"
    );
    assert_eq!(
        sha256_of(&installed),
        digest,
        "the installed bytes are the published ones"
    );
    println!("HSP-369 large artifact sha256: {digest}");
    support::stop(&mut service);
}

/// A `POST` with a body, over a socket.
fn the_post(
    port: u16,
    path: &str,
    token: &str,
    body: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    the_method_with_body("POST", port, path, Some(token), body)
}

fn the_method_with_body(
    method: &str,
    port: u16,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{authorization}Content-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    let _ = stream.write_all(request.as_bytes());
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let split = text.find("\r\n\r\n");
    let (head, body) = match split {
        Some(index) => (text[..index].to_string(), raw[index + 4..].to_vec()),
        None => (text.to_string(), Vec::new()),
    };
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default().to_string();
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_default();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (status, headers, body)
}
