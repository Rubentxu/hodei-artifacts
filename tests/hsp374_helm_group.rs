//! HSP-374: the classic Helm group with a real client.
//!
//! A group of classic chart repositories composes the `index.yaml` its
//! members offer: every chart version belongs to one member, the URL the
//! client downloads from names the chart and the bytes it is announced with
//! without naming the member that owns it, the provenance is served beside
//! the chart it signs, a name the account already holds hosted is never
//! served from an upstream, a version two members offer with other bytes is
//! an explicit conflict, and the group never publishes.
//!
//! The client is the real `helm`: the index is read by `helm repo update`
//! and the charts are pulled by `helm pull --verify`, which checks the
//! provenance against the keyring the suite signs the charts with.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};
use support::lab::Upstream;
use support::{Curl, Deployment, FIRST_ACCOUNT};

/// The version every chart of the fixtures carries.
const VERSION: &str = "0.1.0";

/// The group of the fixtures.
const GROUP: &str = "helm-combined";

/// The hosted member of the fixtures.
const HOSTED: &str = "helm-internal";

/// The proxy member of the fixtures.
const PROXY: &str = "helm-upstream";

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// The real client, with its own home so it never reads the machine's.
struct HelmClient {
    binary: String,
    root: PathBuf,
}

impl HelmClient {
    fn new(root: &Path) -> Self {
        let binary = std::env::var("HELM_BIN")
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/home/linuxbrew/.linuxbrew/bin/helm".to_string());
        let output = Command::new(&binary)
            .arg("version")
            .output()
            .expect("the real helm client is installed");
        assert!(output.status.success(), "helm version failed");
        let version = String::from_utf8_lossy(&output.stdout);
        assert!(
            version.contains("v4."),
            "the suite needs helm v4: {version}"
        );
        Self {
            binary,
            root: root.to_path_buf(),
        }
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.run_in(&self.root.clone(), args)
    }

    /// The client runs in a directory of its own, so two charts of the same
    /// name never fight for the same directory.
    fn run_in(&self, directory: &Path, args: &[&str]) -> Result<String, String> {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.root)
            .env("HELM_DATA_HOME", self.root.join("helm/data"))
            .env("HELM_CONFIG_HOME", self.root.join("helm/config"))
            .env("HELM_CACHE_HOME", self.root.join("helm/cache"))
            .current_dir(directory)
            .output()
            .expect("helm runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        if output.status.success() {
            Ok(text)
        } else {
            Err(text)
        }
    }
}

/// The key ring the fixtures sign their charts with.
struct TheRing {
    home: PathBuf,
    name: String,
}

impl TheRing {
    fn new(root: &Path) -> Self {
        let home = root.join("gnupg");
        std::fs::create_dir_all(&home).expect("the gpg home exists");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
                .expect("the gpg home is private");
        }
        let name = format!("hodei-it-{}", std::process::id());
        let spec = home.join("keyspec");
        std::fs::write(
            &spec,
            format!(
                "%no-protection\nKey-Type: RSA\nKey-Length: 2048\nName-Real: {name}\nName-Email: it@hodei.local\n%commit\n"
            ),
        )
        .expect("the key spec is written");
        let run = |args: &[&str]| {
            let output = Command::new("gpg")
                .args(["--batch", "--homedir"])
                .arg(&home)
                .args(args)
                .output()
                .expect("gpg runs");
            assert!(
                output.status.success(),
                "gpg {args:?} failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["--gen-key", spec.to_str().expect("the key spec path")]);
        run(&[
            "--export",
            "-o",
            home.join("pubring.gpg")
                .to_str()
                .expect("public keyring path"),
        ]);
        run(&[
            "--export-secret-keys",
            "-o",
            home.join("secring.gpg")
                .to_str()
                .expect("secret keyring path"),
        ]);
        Self { home, name }
    }

    fn public_keyring(&self) -> PathBuf {
        self.home.join("pubring.gpg")
    }

    fn secret_keyring(&self) -> PathBuf {
        self.home.join("secring.gpg")
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A chart of the fixtures, signed by the ring of the suite.
///
/// The `label` is the directory the chart is built and packaged in: two
/// charts of the same name and version live apart, and their bytes differ.
fn the_signed_chart(
    helm: &HelmClient,
    ring: &TheRing,
    root: &Path,
    name: &str,
    description: &str,
    label: &str,
) -> (PathBuf, PathBuf) {
    let work = root.join(label);
    std::fs::create_dir_all(&work).expect("the working directory exists");
    helm.run_in(&work, &["create", name])
        .expect("the chart is created");
    let chart = work.join(name);
    let manifest = std::fs::read_to_string(chart.join("Chart.yaml")).expect("Chart.yaml exists");
    let manifest = manifest
        .replace("version: 0.1.0", &format!("version: {VERSION}"))
        .replace(
            "description: A Helm chart for Kubernetes",
            &format!("description: {description}"),
        );
    std::fs::write(chart.join("Chart.yaml"), manifest).expect("the chart version is pinned");
    helm.run(&[
        "package",
        chart.to_str().expect("chart path"),
        "--destination",
        work.to_str().expect("destination path"),
        "--sign",
        "--key",
        &ring.name,
        "--keyring",
        ring.secret_keyring().to_str().expect("secret keyring path"),
    ])
    .expect("the chart is packaged and signed by helm");
    (
        work.join(format!("{name}-{VERSION}.tgz")),
        work.join(format!("{name}-{VERSION}.tgz.prov")),
    )
}

fn the_allowed_hosts(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The `index.yaml` of the controlled upstream: one chart, with its digest.
fn the_upstream_index(name: &str, digest: &str) -> Vec<u8> {
    format!(
        "apiVersion: v1\nentries:\n  {name}:\n    - apiVersion: v2\n      name: {name}\n      version: {VERSION}\n      digest: {digest}\n      urls: [charts/{name}-{VERSION}.tgz]\ngenerated: \"2026-12-03T00:00:00Z\"\n"
    )
    .into_bytes()
}

/// The members of the fixtures: the hosted one and the proxy one.
fn the_members(upstream: &Upstream) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"key": HOSTED, "format": "helm"}),
        serde_json::json!({"key": PROXY, "format": "helm", "proxy": {"upstream": {
            "id": "helm-group-fixture", "url": upstream.base(), "scopes": ["/"], "max_bytes": 4_194_304
        }}}),
    ]
}

/// The group of the fixtures, with the reservation it declares.
fn the_groups(namespaces: Option<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut group = serde_json::json!({
        "key": GROUP, "format": "helm", "members": [HOSTED, PROXY]
    });
    if let Some(namespaces) = namespaces {
        group["namespaces"] = namespaces;
    }
    vec![group]
}

/// The chart of the hosted member, published through the API.
fn the_publication(
    port: u16,
    repository: &str,
    name: &str,
    archive: &Path,
    provenance: Option<&Path>,
    token: &str,
) -> u16 {
    let published = Curl::call(
        port,
        "PUT",
        &format!("/helm/{repository}/charts/{name}-{VERSION}.tgz"),
        token,
        Some(archive),
        Some("application/gzip"),
        None,
    )
    .run()
    .status;
    if let Some(provenance) = provenance {
        let signed = Curl::call(
            port,
            "PUT",
            &format!("/helm/{repository}/charts/{name}-{VERSION}.tgz.prov"),
            token,
            Some(provenance),
            Some("text/plain"),
            None,
        )
        .run()
        .status;
        assert!(
            matches!(signed, 200 | 201),
            "the provenance was not published: {signed}"
        );
    }
    published
}

/// The index of the group, read with the API.
fn the_group_index(port: u16, token: &str, into: &Path) -> serde_yaml::Value {
    let answer = Curl::call(
        port,
        "GET",
        &format!("/helm/{GROUP}/index.yaml"),
        token,
        None,
        None,
        Some(into),
    )
    .run();
    assert_eq!(
        answer.status,
        200,
        "the group index is not readable: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let _ = &answer;
    serde_yaml::from_slice(&std::fs::read(into).expect("the index is written"))
        .expect("the index is yaml")
}

/// The URL the index announces for a chart version.
fn the_announced_url(index: &serde_yaml::Value, name: &str) -> String {
    index["entries"][name][0]["urls"][0]
        .as_str()
        .expect("the index announces a url")
        .to_string()
}

/// The client reads the index of the group and pulls from it.
fn the_client_reads_the_group(helm: &HelmClient, port: u16, token: &str) {
    let repo_url = format!("http://127.0.0.1:{port}/helm/{GROUP}/");
    helm.run(&[
        "repo",
        "add",
        "combined",
        &repo_url,
        "--username",
        "alice",
        "--password",
        token,
    ])
    .expect("the group is added with Basic credentials");
    helm.run(&["repo", "update"])
        .expect("helm reads the composed index");
}

/// The group composes the hosted and the proxy member, and the client pulls
/// from the composition: the chart of each member, with its provenance.
#[test]
fn the_helm_client_composes_a_group_of_a_hosted_and_a_proxy_repository() {
    assert!(
        Command::new("gpg").arg("--version").output().is_ok(),
        "gpg is required"
    );
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (internal_archive, internal_provenance) = the_signed_chart(
        &helm,
        &ring,
        root,
        "internal",
        "the hosted chart",
        "hosted-internal",
    );
    let (demo_archive, demo_provenance) = the_signed_chart(
        &helm,
        &ring,
        root,
        "demo",
        "the upstream chart",
        "upstream-demo",
    );
    let internal = std::fs::read(&internal_archive).expect("the hosted chart exists");
    let demo = std::fs::read(&demo_archive).expect("the upstream chart exists");

    let upstream = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_upstream_index("demo", &sha256(&demo)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &demo, None);
    upstream.put(
        &format!("charts/demo-{VERSION}.tgz.prov"),
        &std::fs::read(&demo_provenance).expect("the provenance exists"),
        None,
    );

    deployment.seed_repositories(&the_members(&upstream));
    deployment.seed_groups_raw(&the_groups(None));
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let port = service.port;

    // The group never publishes: the write gate refuses it.
    let refused = Curl::call(
        port,
        "PUT",
        &format!("/helm/{GROUP}/charts/internal-{VERSION}.tgz"),
        &token,
        Some(&internal_archive),
        Some("application/gzip"),
        None,
    )
    .run()
    .status;
    assert_eq!(refused, 405, "a group accepted a client publication");

    assert!(
        matches!(
            the_publication(
                port,
                HOSTED,
                "internal",
                &internal_archive,
                Some(&internal_provenance),
                &token
            ),
            200 | 201
        ),
        "the hosted chart was not published"
    );

    the_client_reads_the_group(&helm, port, &token);
    let pulled = root.join("pulled");
    std::fs::create_dir_all(&pulled).expect("the pull destination exists");
    for (name, expected) in [("internal", &internal), ("demo", &demo)] {
        helm.run(&[
            "pull",
            &format!("combined/{name}"),
            "--version",
            VERSION,
            "--verify",
            "--keyring",
            ring.public_keyring().to_str().expect("public keyring path"),
            "--destination",
            pulled.to_str().unwrap(),
        ])
        .expect("the group serves the chart with its provenance");
        assert_eq!(
            &std::fs::read(pulled.join(format!("{name}-{VERSION}.tgz"))).unwrap(),
            expected,
            "the group changed the bytes of the chart of {name}"
        );
    }

    // The composed index names both charts, with the bytes each member
    // holds, and it never names the member that owns them.
    let index_path = root.join("group-index.yaml");
    let index = the_group_index(port, &token, &index_path);
    let text = String::from_utf8_lossy(&std::fs::read(&index_path).unwrap()).into_owned();
    for (name, expected) in [("internal", &internal), ("demo", &demo)] {
        let url = the_announced_url(&index, name);
        assert!(
            url.starts_with("_group/"),
            "the index does not name the group: {url}"
        );
        assert_eq!(
            index["entries"][name][0]["digest"].as_str().unwrap(),
            sha256(expected)
        );
    }
    assert!(
        !text.contains(HOSTED) && !text.contains(PROXY),
        "the index names the members: {text}"
    );
    support::stop(&mut service);
}

/// A name the account already holds hosted is never served from an
/// upstream: the hosted one answers, and the upstream is not asked.
#[test]
fn a_name_the_account_holds_hosted_is_never_served_from_the_upstream() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (hosted_archive, hosted_provenance) =
        the_signed_chart(&helm, &ring, root, "demo", "the hosted demo", "hosted-demo");
    let (upstream_archive, upstream_provenance) = the_signed_chart(
        &helm,
        &ring,
        root,
        "demo",
        "the upstream demo",
        "upstream-demo",
    );
    let hosted = std::fs::read(&hosted_archive).expect("the hosted demo exists");
    let upstream_demo = std::fs::read(&upstream_archive).expect("the upstream demo exists");
    assert_ne!(
        hosted, upstream_demo,
        "the two charts of the fixture are the same bytes"
    );

    let upstream = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_upstream_index("demo", &sha256(&upstream_demo)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &upstream_demo, None);
    upstream.put(
        &format!("charts/demo-{VERSION}.tgz.prov"),
        &std::fs::read(&upstream_provenance).expect("the provenance exists"),
        None,
    );

    deployment.seed_repositories(&the_members(&upstream));
    deployment.seed_groups_raw(&the_groups(None));
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let port = service.port;
    assert!(
        matches!(
            the_publication(
                port,
                HOSTED,
                "demo",
                &hosted_archive,
                Some(&hosted_provenance),
                &token
            ),
            200 | 201
        ),
        "the hosted demo was not published"
    );

    let index_path = root.join("held-index.yaml");
    let index = the_group_index(port, &token, &index_path);
    assert_eq!(
        index["entries"]["demo"][0]["digest"].as_str().unwrap(),
        sha256(&hosted),
        "the group announced the bytes of the upstream for a name the account holds hosted"
    );
    assert_eq!(
        upstream.hits(&format!("charts/demo-{VERSION}.tgz")),
        0,
        "the upstream was asked for a name the account holds hosted"
    );
    support::stop(&mut service);
}

/// The reservation of the group keeps a name out of the public upstream.
#[test]
fn a_reserved_name_is_never_served_from_the_upstream() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (demo_archive, demo_provenance) = the_signed_chart(
        &helm,
        &ring,
        root,
        "demo",
        "the upstream chart",
        "upstream-demo",
    );
    let demo = std::fs::read(&demo_archive).expect("the upstream chart exists");

    let upstream = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_upstream_index("demo", &sha256(&demo)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &demo, None);
    upstream.put(
        &format!("charts/demo-{VERSION}.tgz.prov"),
        &std::fs::read(&demo_provenance).expect("the provenance exists"),
        None,
    );

    deployment.seed_repositories(&the_members(&upstream));
    deployment.seed_groups_raw(&the_groups(Some(serde_json::json!({"reserved": ["demo"]}))));
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let port = service.port;

    let index_path = root.join("reserved-index.yaml");
    let index = the_group_index(port, &token, &index_path);
    assert!(
        index["entries"].get("demo").is_none(),
        "the group announced a reserved name"
    );
    // The URL of the upstream chart is not served either, and the upstream
    // is not contacted to answer it.
    let upstream_url = format!(
        "_group/1/demo/{VERSION}/{}/demo-{VERSION}.tgz",
        sha256(&demo)
    );
    let denied = Curl::call(
        port,
        "GET",
        &format!("/helm/{GROUP}/{upstream_url}"),
        &token,
        None,
        None,
        None,
    )
    .run()
    .status;
    assert_eq!(denied, 404, "the group served a reserved name");
    assert_eq!(
        upstream.hits(&format!("charts/demo-{VERSION}.tgz")),
        0,
        "the upstream was contacted for a reserved name"
    );
    support::stop(&mut service);
}

/// Two members that offer the same version of a chart with other bytes are
/// an explicit conflict: the composition never chooses silently.
#[test]
fn two_members_that_offer_a_version_with_other_bytes_are_a_conflict() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (first_archive, _) =
        the_signed_chart(&helm, &ring, root, "clash", "the first chart", "first");
    let (second_archive, _) =
        the_signed_chart(&helm, &ring, root, "clash", "the second chart", "second");
    let first = std::fs::read(&first_archive).expect("the first chart exists");
    let second = std::fs::read(&second_archive).expect("the second chart exists");
    assert_ne!(first, second, "the two charts of the fixture are the same");

    deployment.seed_repositories(&[
        serde_json::json!({"key": HOSTED, "format": "helm"}),
        serde_json::json!({"key": "helm-second", "format": "helm"}),
    ]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": GROUP, "format": "helm", "members": [HOSTED, "helm-second"]
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    assert!(
        matches!(
            the_publication(port, HOSTED, "clash", &first_archive, None, &token),
            200 | 201
        ),
        "the first chart was not published"
    );
    assert!(
        matches!(
            the_publication(port, "helm-second", "clash", &second_archive, None, &token),
            200 | 201
        ),
        "the second chart was not published"
    );

    let answer = Curl::call(
        port,
        "GET",
        &format!("/helm/{GROUP}/index.yaml"),
        &token,
        None,
        None,
        None,
    )
    .run();
    assert_eq!(
        answer.status,
        409,
        "the group chose one of two versions with other bytes: {}",
        String::from_utf8_lossy(&answer.body)
    );
    support::stop(&mut service);
}

/// A member that fails stops the composition: the index of a group whose
/// upstream is down is not a catalog that quietly says something else.
#[test]
fn a_member_that_fails_stops_the_composition() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (internal_archive, _) = the_signed_chart(
        &helm,
        &ring,
        root,
        "internal",
        "the hosted chart",
        "hosted-internal",
    );
    let (demo_archive, _) = the_signed_chart(
        &helm,
        &ring,
        root,
        "demo",
        "the upstream chart",
        "upstream-demo",
    );
    let demo = std::fs::read(&demo_archive).expect("the upstream chart exists");

    let upstream = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_upstream_index("demo", &sha256(&demo)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &demo, None);

    deployment.seed_repositories(&the_members(&upstream));
    deployment.seed_groups_raw(&the_groups(None));
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let port = service.port;
    assert!(
        matches!(
            the_publication(port, HOSTED, "internal", &internal_archive, None, &token),
            200 | 201
        ),
        "the hosted chart was not published"
    );

    // The upstream of the proxy member is gone: the group does not answer
    // with a catalog that is missing what that member holds.
    support::lab::Upstream::disconnect(&upstream);
    let answer = Curl::call(
        port,
        "GET",
        &format!("/helm/{GROUP}/index.yaml"),
        &token,
        None,
        None,
        None,
    )
    .run();
    assert!(
        matches!(answer.status, 502 | 503),
        "the group answered a partial catalog with the status {}: {}",
        answer.status,
        String::from_utf8_lossy(&answer.body)
    );
    support::stop(&mut service);
}

/// A member the principal cannot read is omitted from the composition,
/// without saying it exists, and what it holds stays reserved.
#[test]
fn a_member_the_principal_cannot_read_is_omitted_from_the_group() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let ring = TheRing::new(root);
    let (internal_archive, _) = the_signed_chart(
        &helm,
        &ring,
        root,
        "internal",
        "the hosted chart",
        "hosted-internal",
    );
    let (demo_archive, _) = the_signed_chart(
        &helm,
        &ring,
        root,
        "demo",
        "the upstream chart",
        "upstream-demo",
    );
    let demo = std::fs::read(&demo_archive).expect("the upstream chart exists");

    let upstream = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_upstream_index("demo", &sha256(&demo)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &demo, None);

    deployment.seed_repositories(&the_members(&upstream));
    deployment.seed_groups_raw(&the_groups(None));

    // Alice reads the group and the hosted member, but not the proxy one:
    // Cedar decides on the group AND on each member.
    let mut policy = String::new();
    policy.push_str(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"UploadAsset\", resource);\n"
    ));
    for key in [GROUP, HOSTED] {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource == Artifacts::Repository::\"hrn:hodei:artifacts:eu:{FIRST_ACCOUNT}:repository/{key}\");\n"
        ));
    }
    deployment.write_policy(&policy);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let port = service.port;
    assert!(
        matches!(
            the_publication(port, HOSTED, "internal", &internal_archive, None, &token),
            200 | 201
        ),
        "the hosted chart was not published"
    );

    let index_path = root.join("hidden-index.yaml");
    let index = the_group_index(port, &token, &index_path);
    assert!(
        index["entries"].get("internal").is_some(),
        "the readable member was not composed"
    );
    assert!(
        index["entries"].get("demo").is_none(),
        "the unreadable member contributed to the composition"
    );
    let text = String::from_utf8_lossy(&std::fs::read(&index_path).unwrap()).into_owned();
    assert!(
        !text.contains(PROXY),
        "the index names the unreadable member: {text}"
    );
    assert_eq!(
        upstream.hits(&format!("charts/demo-{VERSION}.tgz")),
        0,
        "the unreadable member was consulted"
    );
    support::stop(&mut service);
}
