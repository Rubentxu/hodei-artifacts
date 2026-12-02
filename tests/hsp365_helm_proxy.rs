//! HSP-365: the classic Helm proxy with a real client and controlled upstream.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};
use support::lab::{Doc, Upstream};
use support::{Curl, Deployment, FIRST_ACCOUNT};

const REPOSITORY: &str = "helm-mirror";
const VERSION: &str = "0.1.0";

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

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
        if output.status.success() {
            Ok(text)
        } else {
            Err(text)
        }
    }
}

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

fn the_chart(helm: &HelmClient, name: &str) -> PathBuf {
    helm.run(&["create", name]).expect("the chart is created");
    let chart = helm.root.join(name);
    let manifest = std::fs::read_to_string(chart.join("Chart.yaml")).expect("Chart.yaml exists");
    let manifest = manifest.replace("version: 0.1.0", &format!("version: {VERSION}"));
    std::fs::write(chart.join("Chart.yaml"), manifest).expect("the chart version is pinned");
    chart
}

fn the_allowed_hosts(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

fn the_index(demo_digest: &str, redirect_digest: &str, bad_digest: &str) -> Vec<u8> {
    format!(
        r#"apiVersion: v1
entries:
  demo:
    - apiVersion: v2
      appVersion: "1.0"
      created: "2026-12-02T00:00:00Z"
      description: controlled upstream fixture
      digest: {demo_digest}
      name: demo
      urls:
        - charts/demo-{VERSION}.tgz
      version: {VERSION}
  redirected:
    - apiVersion: v2
      created: "2026-12-02T00:00:00Z"
      digest: {redirect_digest}
      name: redirected
      urls:
        - charts/redirected-{VERSION}.tgz
      version: {VERSION}
  bad-digest:
    - apiVersion: v2
      created: "2026-12-02T00:00:00Z"
      digest: {bad_digest}
      name: bad-digest
      urls:
        - charts/bad-digest-{VERSION}.tgz
      version: {VERSION}
  untrusted:
    - apiVersion: v2
      created: "2026-12-02T00:00:00Z"
      digest: {demo_digest}
      name: untrusted
      urls:
        - https://charts.invalid/untrusted-{VERSION}.tgz
      version: {VERSION}
generated: "2026-12-02T00:00:00Z"
"#
    )
    .into_bytes()
}

#[test]
fn the_helm_client_updates_pulls_verifies_and_uses_offline_cache_through_proxy() {
    assert!(
        Command::new("gpg").arg("--version").output().is_ok(),
        "gpg is required"
    );
    let deployment = Deployment::new();
    let root = deployment.directory.path();
    let helm = HelmClient::new(root);
    let chart_dir = the_chart(&helm, "demo");
    let ring = TheRing::new(root);
    helm.run(&[
        "package",
        chart_dir.to_str().expect("chart path"),
        "--destination",
        root.to_str().expect("destination path"),
        "--sign",
        "--key",
        &ring.name,
        "--keyring",
        ring.secret_keyring().to_str().expect("secret keyring path"),
    ])
    .expect("the chart is packaged and signed by helm");
    let archive_path = root.join(format!("demo-{VERSION}.tgz"));
    let provenance_path = root.join(format!("demo-{VERSION}.tgz.prov"));
    let archive = std::fs::read(&archive_path).expect("the chart archive exists");
    let provenance = std::fs::read(&provenance_path).expect("the signed provenance exists");
    let digest = sha256(&archive);

    let upstream = Upstream::start();
    let redirect_target = Upstream::start();
    upstream.put(
        "index.yaml",
        &the_index(&digest, &digest, &"0".repeat(64)),
        None,
    );
    upstream.put(&format!("charts/demo-{VERSION}.tgz"), &archive, None);
    upstream.put(
        &format!("charts/demo-{VERSION}.tgz.prov"),
        &provenance,
        None,
    );
    upstream.put(&format!("charts/bad-digest-{VERSION}.tgz"), &archive, None);
    upstream.put_doc(
        &format!("charts/redirected-{VERSION}.tgz"),
        Doc::new(b"redirected chart is never fetched")
            .redirect(&format!("{}/private-chart.tgz", redirect_target.origin())),
    );

    deployment.seed_repositories(&[serde_json::json!({
        "key": REPOSITORY,
        "format": "helm",
        "proxy": {
            "upstream": {
                "id": "helm-fixture",
                "url": upstream.base(),
                "scopes": ["/"],
                "max_bytes": 4_194_304,
            }
        }
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed_hosts = the_allowed_hosts(&[upstream.port()]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed_hosts)]);
    let helm = HelmClient::new(root);
    let direct_index_path = root.join("direct-index.yaml");
    let direct_index = Curl::call(
        service.port,
        "GET",
        &format!("/helm/{REPOSITORY}/index.yaml"),
        &token,
        None,
        None,
        Some(&direct_index_path),
    )
    .run();
    let direct_index_body =
        std::fs::read(&direct_index_path).expect("the proxy index response is written");
    assert_eq!(
        direct_index.status,
        200,
        "direct proxy index failed: {}\\n{}",
        String::from_utf8_lossy(&direct_index_body),
        deployment.the_log()
    );
    let repo_url = format!("http://127.0.0.1:{}/helm/{REPOSITORY}/", service.port);
    helm.run(&[
        "repo",
        "add",
        "hodei",
        &repo_url,
        "--username",
        "alice",
        "--password",
        &token,
    ])
    .expect("the helm repository is added with Basic credentials");
    helm.run(&["repo", "update"])
        .expect("helm fetches the mirrored index");

    let index_path = root.join("mirrored-index.yaml");
    let index = Curl::call(
        service.port,
        "GET",
        &format!("/helm/{REPOSITORY}/index.yaml"),
        &token,
        None,
        None,
        Some(&index_path),
    )
    .run();
    let index_bytes = std::fs::read(&index_path).expect("the mirrored index is written");
    assert_eq!(
        index.status,
        200,
        "{}",
        String::from_utf8_lossy(&index_bytes)
    );
    let index_text = String::from_utf8_lossy(&index_bytes);
    assert!(index_text.contains("charts/demo-0.1.0.tgz"));
    assert!(
        !index_text.contains("charts.invalid"),
        "an unapproved origin escaped into the mirrored index"
    );

    let publication = Curl::call(
        service.port,
        "PUT",
        &format!("/helm/{REPOSITORY}/charts/demo-{VERSION}.tgz"),
        &token,
        Some(&archive_path),
        Some("application/gzip"),
        None,
    )
    .run();
    assert_eq!(
        publication.status, 405,
        "a proxy accepted a client publication"
    );

    let pulled = root.join("pulled");
    std::fs::create_dir_all(&pulled).expect("the pull destination exists");
    helm.run(&[
        "pull",
        "hodei/demo",
        "--version",
        VERSION,
        "--verify",
        "--keyring",
        ring.public_keyring().to_str().expect("public keyring path"),
        "--destination",
        pulled.to_str().expect("pull destination path"),
    ])
    .expect("helm verifies the chart and its original provenance");
    let downloaded = std::fs::read(pulled.join(format!("demo-{VERSION}.tgz")))
        .expect("helm downloaded the chart");
    assert_eq!(downloaded, archive, "the mirror changed signed chart bytes");

    let provenance_path = root.join("mirrored-chart.prov");
    let provenance_answer = Curl::call(
        service.port,
        "GET",
        &format!("/helm/{REPOSITORY}/charts/demo-{VERSION}.tgz.prov"),
        &token,
        None,
        None,
        Some(&provenance_path),
    )
    .run();
    let mirrored_provenance =
        std::fs::read(&provenance_path).expect("the mirrored provenance is written");
    assert_eq!(provenance_answer.status, 200);
    assert_eq!(
        mirrored_provenance, provenance,
        "the mirror changed the signed .prov bytes"
    );
    assert!(upstream.hits(&format!("charts/demo-{VERSION}.tgz")) > 0);
    assert!(upstream.hits(&format!("charts/demo-{VERSION}.tgz.prov")) > 0);

    let bad_digest_pull = helm.run(&[
        "pull",
        "hodei/bad-digest",
        "--version",
        VERSION,
        "--destination",
        pulled.to_str().expect("pull destination path"),
    ]);
    assert!(
        bad_digest_pull.is_err(),
        "helm accepted a chart whose bytes violate the index digest"
    );
    assert!(upstream.hits(&format!("charts/bad-digest-{VERSION}.tgz")) > 0);

    let redirected = helm.run(&[
        "pull",
        "hodei/redirected",
        "--version",
        VERSION,
        "--destination",
        pulled.to_str().expect("pull destination path"),
    ]);
    assert!(
        redirected.is_err(),
        "a redirect outside the allowlist was followed"
    );
    assert_eq!(
        redirect_target.hits("private-chart.tgz"),
        0,
        "the proxy leaked a redirected fetch"
    );

    support::lab::Upstream::disconnect(&upstream);
    helm.run(&[
        "pull",
        "hodei/demo",
        "--version",
        VERSION,
        "--verify",
        "--keyring",
        ring.public_keyring().to_str().expect("public keyring path"),
        "--destination",
        pulled.to_str().expect("pull destination path"),
    ])
    .expect("the cached mirror serves a verified pull while the upstream is offline");
    support::stop(&mut service);
}
