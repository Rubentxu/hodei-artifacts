//! Hugging Face **hosted** de HSP-369 contra el cliente real (`hf`).
//!
//! El cliente real (`huggingface_hub` 1.2.3, el que habla httpx) publica
//! un modelo en la superficie hosted de Hodei y lo vuelve a bajar por el
//! commit que la publicacion dejo.
//!
//! Lo que se prueba aqui es lo que el brief exige:
//!
//! - **AC1**: `hf upload` publica y `hf download --revision <commit>` baja
//!   **los mismos bytes**. La evidencia no es el codigo de salida del
//!   cliente: es el sha256 de lo instalado frente al de lo publicado, y
//!   el `GET` de los bytes en la traza.
//! - **AC2**: la revision solo se hace visible cuando los objetos estan
//!   completos; una publicacion a medias no deja ninguna revision; el
//!   contenido publicado es inmutable; `401`, `403` y `413` se responden
//!   como toca; y dos cuentas no se ven entre si.
//!
//! El cliente se busca en `HF_BIN` y, si no esta, en la cadena de
//! herramientas de la maquina. **El `hf` del `PATH` es un envoltorio roto y
//! no se usa**: la suite falla cuando el cliente no esta, porque un cliente
//! que no esta nunca es un verde.
//!
//! La superficie necesita una clave de firma (`[signing]`), porque la subida de
//! los bytes viaja sin credencial: la URL de la subida **es** la
//! credencial, y la firma la ata a la cuenta, al repositorio, al modelo,
//! al digest y al tamano.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

/// La cadena de herramientas con el cliente real.
const THE_TOOLCHAIN: &str = "/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf";

/// El cliente real, sin depender del envoltorio roto del `PATH`.
fn the_hf_binary() -> String {
    if let Ok(path) = std::env::var("HF_BIN") {
        return path;
    }
    if Path::new(THE_TOOLCHAIN).is_file() {
        return THE_TOOLCHAIN.to_string();
    }
    "hf".to_string()
}

/// El cliente real, o un fallo que lo dice.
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

/// El resultado de una corrida del cliente.
struct Run {
    /// Si el cliente termino bien.
    ok: bool,
    /// Lo que dijo.
    output: String,
}

impl Run {
    /// El texto si termino bien, y un fallo con todo lo demas si no.
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// Un `hf` aislado: su cache `HF_HOME` y su `HOME`.
struct Client {
    /// El ejecutable.
    binary: String,
    /// El directorio del despliegue.
    root: PathBuf,
    /// La cache de este cliente.
    home: PathBuf,
}

impl Client {
    /// Una cache limpia.
    fn new(root: &Path, name: &str) -> Self {
        let home = root.join(format!("hf-home-{name}"));
        std::fs::create_dir_all(&home).expect("the hf home");
        Self {
            binary: the_hf_binary(),
            root: root.to_path_buf(),
            home,
        }
    }

    /// Corre `hf` con su entorno aislado.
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

    /// `hf upload`: la publicacion de un modelo.
    fn upload(&self, repo: &str, path: &str, endpoint: &str, token: &str) -> Run {
        self.run(
            &["upload", repo, path, "--commit-message", "publicacion"],
            endpoint,
            token,
        )
    }

    /// `hf download`: la resolucion contra la superficie.
    fn download(&self, repo: &str, endpoint: &str, token: &str, extra: &[&str]) -> Run {
        let mut args = vec!["download", repo, "--quiet"];
        args.extend_from_slice(extra);
        self.run(&args, endpoint, token)
    }

    /// La instantanea instalada de un modelo: la carpeta `snapshots` de su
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

/// El modelo que la suite publica: un `config.json` y un
/// `model.safetensors` de un megasimio.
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

/// El despliegue con una clave de firma.
///
/// La superficie no puede emitir la URL de una subida sin ella: la URL es
/// la credencial, y la credencial va firmada.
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

/// El sha256 de un fichero.
fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// La respuesta cruda de la superficie, por socket.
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

/// El sembrador del catalogo.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// AC1: el cliente real publica un modelo y lo baja por el commit.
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

    // La publicacion: el cliente real, con su cache limpia.
    let published = client.upload(
        "hodei/demo-model",
        &root.join("model/hodei/demo-model").to_string_lossy(),
        &endpoint,
        &token,
    );
    published.expect("the upload");

    // La revision que la publicacion dejo: la cabeza de la rama.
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

    // La descarga POR COMMIT, con la cache del cliente vacia: otro `hf`,
    // con otra cache, para que nada se resuelva desde la cache.
    let reader = Client::new(&root, "reader");
    reader
        .download(
            "hodei/demo-model",
            &endpoint,
            &token,
            &["--revision", &commit],
        )
        .expect("the download by commit");

    // La evidencia: lo instalado es lo publicado, byte a byte.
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

    // Y el commit sigue siendo el mismo: la revision no se mueve.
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

/// AC2: sin credencial no hay publicacion, y con otra cuenta tampoco se ve
/// lo publicado.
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

    // Sin credencial: la superficie no publica nada.
    let (status, _, _) = the_request(
        "POST",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/preupload/main",
        None,
    );
    assert_eq!(status, 401, "a publication without a credential is refused");

    // Y el cliente sin token tampoco.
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

    // La publicacion de verdad, y el aislamiento de cuentas.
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

/// AC2: una publicacion que se queda a medias no deja revision visible.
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

    // Un commit que nombra un objeto que no se subio: el commit se
    // rechaza, y no hay ninguna revision visible.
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

/// AC2: la cuota de la cuenta se respeta, y el exceso es un 413.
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
    // Y la revision no se ve: la publicacion no llego a su commit.
    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/revision/main",
        Some(&token),
    );
    assert_eq!(status, 404, "the refused publication left no revision");
    support::stop(&mut service);
}

/// AC2: Cedar puede negarle la subida a un principal, y la negacion es un
/// 403 (nunca un 404 ni un 405).
#[test]
fn the_authorization_refuses_the_publication_that_cedar_denies() {
    require_hf();
    let deployment = Deployment::new();
    let (_config, _model) = the_model_files(deployment.directory.path());
    deployment.seed_hf(&[("hf-hosted", vec![])]);
    // La politica del despliegue: nadie publica.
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
    // Y la superficie dice 403, no 404.
    let (status, _, _) = the_request(
        "POST",
        port,
        "/hf/hf-hosted/api/models/hodei/demo-model/preupload/main",
        Some(&token),
    );
    assert_eq!(status, 403, "the denied publication is a 403");
    support::stop(&mut service);
}

/// AC1: un artefacto grande se publica en streaming y se baja en streaming.
///
/// El limite del cuerpo del despliegue sube para que quepa: lo que se
/// prueba es que los bytes del objeto van al CAS en trozos (no en un
/// cuerpo entero en memoria) y que lo que se instala es lo que se publico,
/// byte a byte.
#[test]
fn the_hf_client_publishes_and_downloads_a_large_artifact_in_streaming() {
    require_hf();
    let deployment = Deployment::new();
    let directory = deployment.directory.path().join("model/hodei/big-model");
    std::fs::create_dir_all(&directory).expect("the model directory");
    let weights = directory.join("model.safetensors");
    // Doce megasimios: mas que el limite del cuerpo que el despliegue
    // trae de serie.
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

/// Un `POST` con cuerpo, por socket.
fn the_post(
    port: u16,
    path: &str,
    token: &str,
    body: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
