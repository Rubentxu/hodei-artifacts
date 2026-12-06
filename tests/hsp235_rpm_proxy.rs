//! HSP-235: the RPM proxy serves the upstream's repodata **as is**.
//!
//! An rpm repository in proxy mode does not rebuild foreign repodata: it
//! fetches it from its upstream and serves it byte for byte, with the upstream's signature
//! and with the upstream's key. What is measured here, against the real
//! service:
//!
//! - the `repomd.xml` that is served is **the upstream's**, not a rebuilt
//!   document;
//! - the signature that is served is the upstream's, and the key that is served is
//!   the upstream's, not the hub's;
//! - the metadata is served **only** if it meets the checksum it declares: the
//!   one its own name announces, or the one the cached `repomd`
//!   declares;
//! - a metadata that does not meet its checksum is **not** served, and neither is one that the
//!   `repomd` does not declare;
//! - a path outside the upstream's scopes does not exist for that proxy;
//! - without network, the cache serves what was already downloaded and does not invent the rest;
//! - the trust gate is also applied to the proxy path;
//! - a **real `dnf` client** installs a **real** package through the direct proxy,
//!   installs it again with an empty client cache and a blocked upstream (served
//!   from the committed snapshot), and fails closed on tampered package content.
//!   The client is the `dnf5` of a Fedora container and the package is built with
//!   `rpmbuild` inside it; the upstream stays a local, controlled fixture (HSP-360);
//! - an RPM the client cannot trust is **not installed** when the client's policy
//!   demands the individual package signature (`gpgcheck=1`): the unsigned package
//!   and the package signed by an unauthorized key are both refused (REV-05/HSP-390).
//!   That enforcement is the **client's**, not the proxy's: the fixture's other
//!   cases run `gpgcheck=0` precisely because the individual signature is not a
//!   Hodei guarantee — the proxy's own parts are serving the bytes faithfully and
//!   keeping the metadata checksum, so the client's check is meaningful.
//!
//! The upstream is a local server that this file controls: the
//! `repomd` it signs, the primary it declares and the corrupt metadata that
//! does not meet what its name announces.

mod support;

use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use hodei_artifacts_api::openpgp::MetadataSigner;
use hodei_catalog::yum;
use serde_json::{Value, json};
use sha2::Digest as _;
use support::lab::{Expectation, LabCase, Scope, describe_registry_lab, run_registry_lab_case};
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

/// The proxy repository on the open channel.
const LAB: &str = "rpm-lab";

/// The proxy repository on the **trusted** channel: what separates them is the
/// channel, and nothing else.
const TRUSTED: &str = "rpm-trusted";

/// A third proxy repository over the same upstream: its snapshots are its own.
const OTHER: &str = "rpm-other";

/// The package the upstream publishes in its usual layout.
const PACKAGE_PATH: &str = "Packages/hello-hodei-1.0.0-1.fc40.x86_64.rpm";

/// The package's bytes: **synthetic**. What is measured in this
/// increment is the HTTP path, the checksum and the generation's
/// coherence, not the rpm format: a real package needs
/// `rpmbuild`, which is not here.
const PACKAGE: &[u8] =
    b"a synthetic rpm: the path, the checksum and the generation are what is measured";

/// The revision of the upstream's repodata.
const REVISION: u64 = 1_700_000_000;

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

const CASE_REPOMD: &str = "ac1-the-repomd-of-the-proxy-is-the-one-of-the-upstream";
const TITLE_REPOMD: &str = "el repomd que sirve el proxy es el del upstream, byte a byte";
const CASE_SIGNATURE: &str = "ac1-the-signature-served-is-the-one-of-the-upstream";
const TITLE_SIGNATURE: &str = "la firma que se sirve es la del upstream, no la del hub";
const CASE_KEY: &str = "ac1-the-key-served-is-the-key-of-the-upstream";
const TITLE_KEY: &str = "la clave que se sirve es la del upstream, no la del hub";
const CASE_METADATA: &str = "ac1-the-metadata-of-the-upstream-is-served-with-its-checksum";
const TITLE_METADATA: &str =
    "el metadata del upstream se sirve con el checksum que su nombre declara";
const CASE_CORRUPT: &str = "ac2-metadata-that-does-not-match-its-checksum-is-not-served";
const TITLE_CORRUPT: &str = "un metadata que no cumple el checksum de su nombre no se sirve";
const CASE_ROLLBACK: &str = "ac2-signed-upstream-rollback-is-rejected-after-restart";
const TITLE_ROLLBACK: &str = "un rollback firmado se rechaza y conserva el snapshot tras reinicio";
const CASE_PARTIAL: &str = "ac2-partial-metadata-refresh-keeps-previous-snapshot";
const TITLE_PARTIAL: &str =
    "un refresh parcial no mezcla generaciones y conserva el snapshot previo";
const CASE_EQUIVOCATION: &str = "ac2-same-revision-with-other-repomd-is-equivocation";
const TITLE_EQUIVOCATION: &str =
    "la misma revision firmada con otro repomd es equivocacion y se rechaza";
const CASE_BADSIG: &str = "ac2-invalid-repomd-signature-keeps-the-previous-snapshot";
const TITLE_BADSIG: &str = "una firma de repomd invalida se rechaza y conserva el snapshot previo";
const CASE_DECLARED_SCOPE: &str = "ac3-declared-metadata-outside-the-scope-is-refused";
const TITLE_DECLARED_SCOPE: &str =
    "un repomd firmado que declara metadata fuera de scope no crea snapshot ni toca la red";
const CASE_SECOND: &str = "ac3-second-download-uses-the-committed-snapshot";
const TITLE_SECOND: &str =
    "la segunda descarga usa el snapshot comprometido y no vuelve a bajar metadata";
const CASE_NO_FALLBACK: &str = "ac3-upstream-failure-does-not-fall-back-to-the-upstream";
const TITLE_NO_FALLBACK: &str =
    "con el upstream caido, el primary sale del snapshot y el repomd no se inventa";
const CASE_ISOLATION: &str = "ac3-snapshots-are-isolated-per-repository-and-account";
const TITLE_ISOLATION: &str =
    "los snapshots y su marca de revision se aislan por repositorio y cuenta";
const CASE_UNDECLARED: &str = "ac2-metadata-that-the-repomd-does-not-declare-is-not-served";
const TITLE_UNDECLARED: &str = "un metadata que el repomd no declara no se sirve";
const CASE_PACKAGE: &str = "ac2-the-package-of-the-upstream-is-served";
const TITLE_PACKAGE: &str = "el paquete del upstream se sirve con sus bytes";
const CASE_SCOPE: &str = "ac3-a-path-out-of-the-scope-is-not-served";
const TITLE_SCOPE: &str = "una ruta fuera de los scopes del upstream no se sirve";
const CASE_OFFLINE: &str = "ac3-offline-serves-the-cached-copy-and-not-more";
const TITLE_OFFLINE: &str = "sin red, la cache sirve lo descargado y no inventa lo demas";
const CASE_TRUST: &str = "ac3-the-trust-gate-applies-to-the-proxy-content";
const TITLE_TRUST: &str = "un proxy en el canal trusted no sirve lo que no tiene concesion";
const CASE_PERMISSION: &str = "ac3-cedar-denial-stops-the-rpm-proxy-before-fetch";
const TITLE_PERMISSION: &str = "Cedar deniega la descarga RPM antes de consultar el upstream";
const CASE_DNF_INSTALL: &str = "ac1-a-real-dnf-client-installs-through-the-direct-proxy";
const TITLE_DNF_INSTALL: &str = "un cliente dnf real instala un rpm por el proxy directo";
const CASE_DNF_OFFLINE: &str = "ac1-a-fresh-dnf-client-installs-offline-from-the-proxy-cache";
const TITLE_DNF_OFFLINE: &str =
    "un dnf con cache vacia y upstream bloqueado instala desde la cache del proxy";
const CASE_DNF_TAMPER: &str = "ac2-tampered-package-content-fails-closed-for-a-real-dnf-client";
const TITLE_DNF_TAMPER: &str =
    "contenido de paquete manipulado: dnf falla cerrado y no instala nada";
const CASE_DNF_UNSIGNED: &str =
    "ac2-an-unsigned-package-is-refused-under-gpgcheck-for-a-real-dnf-client";
const TITLE_DNF_UNSIGNED: &str =
    "un rpm sin firma no se instala cuando la politica del cliente exige firma";
const CASE_DNF_UNAUTHORIZED: &str =
    "ac2-a-package-signed-by-an-unauthorized-key-is-refused-for-a-real-dnf-client";
const TITLE_DNF_UNAUTHORIZED: &str =
    "un rpm firmado por una clave no autorizada no se instala con gpgcheck=1";

/// The cases a complete run has to execute.
///
/// They are declared **before** running: a run that only reached some
/// says which did not run, and a report with a case that never ran is
/// green.
const THE_CASES: &[(&str, &str)] = &[
    (CASE_REPOMD, TITLE_REPOMD),
    (CASE_SIGNATURE, TITLE_SIGNATURE),
    (CASE_KEY, TITLE_KEY),
    (CASE_METADATA, TITLE_METADATA),
    (CASE_CORRUPT, TITLE_CORRUPT),
    (CASE_ROLLBACK, TITLE_ROLLBACK),
    (CASE_PARTIAL, TITLE_PARTIAL),
    (CASE_EQUIVOCATION, TITLE_EQUIVOCATION),
    (CASE_BADSIG, TITLE_BADSIG),
    (CASE_DECLARED_SCOPE, TITLE_DECLARED_SCOPE),
    (CASE_SECOND, TITLE_SECOND),
    (CASE_NO_FALLBACK, TITLE_NO_FALLBACK),
    (CASE_ISOLATION, TITLE_ISOLATION),
    (CASE_UNDECLARED, TITLE_UNDECLARED),
    (CASE_PACKAGE, TITLE_PACKAGE),
    (CASE_SCOPE, TITLE_SCOPE),
    (CASE_OFFLINE, TITLE_OFFLINE),
    (CASE_TRUST, TITLE_TRUST),
    (CASE_PERMISSION, TITLE_PERMISSION),
    (CASE_DNF_INSTALL, TITLE_DNF_INSTALL),
    (CASE_DNF_OFFLINE, TITLE_DNF_OFFLINE),
    (CASE_DNF_TAMPER, TITLE_DNF_TAMPER),
    (CASE_DNF_UNSIGNED, TITLE_DNF_UNSIGNED),
    (CASE_DNF_UNAUTHORIZED, TITLE_DNF_UNAUTHORIZED),
];

/// Runs a lab case.
fn a_case(
    id: &str,
    title: &str,
    scope: Scope,
    expectation: Expectation,
    body: impl FnOnce() -> LabCase,
) {
    describe_registry_lab(
        "Laboratorio del proxy rpm — informe",
        &[
            "- **Un upstream, no una red.** El upstream de distribucion es el servidor local del laboratorio: lo que se mide es el camino del proxy rpm con su checksum y su generacion, no la red de una distribucion real. Ni siquiera los casos con cliente real alcanzan un upstream publico.",
            "- **El paquete base es sintetico.** En los casos sin cliente, los bytes del `.rpm` no son un paquete instalable: lo que se mide es el camino HTTP, el checksum y la coherencia de la generacion.",
            "- **El cliente real `dnf` acredita el camino directo.** Los casos `dnf` ejecutan el `dnf5` real de un contenedor Fedora con un rpm real construido con `rpmbuild` dentro de el: instala por el proxy directo, reinstala offline desde el snapshot comprometido y falla cerrado ante contenido manipulado. Su limite: la familia Fedora completa y un upstream publico no estan acreditados aqui.",
            "- **Tres garantias, y cada caso nombra la suya.** La firma de los metadatos (repomd) la verifica el cliente real con `repo_gpgcheck=1` contra la clave que el proxy sirve; el checksum del paquete lo verifica el proxy contra el snapshot comprometido (el contenido manipulado no se sirve); la firma individual del rpm **no es una garantia de Hodei**: el fixture corre `gpgcheck=0` y los paquetes del laboratorio no van firmados, y los casos con `gpgcheck=1` miden que el rechazo de un rpm sin firma o firmado por una clave no autorizada es la exigencia del **cliente**, no del proxy.",
        ],
    );
    run_registry_lab_case(THE_CASES, id, title, scope, expectation, body);
}

// ---------------------------------------------------------------------------
// The lab
// ---------------------------------------------------------------------------

/// The lab's deployment: the fake upstream, the keys and what
/// the upstream publishes.
struct Lab {
    deployment: Deployment,
    upstream: support::lab::Upstream,
    /// The upstream's public key, in armor: the one the proxy serves.
    upstream_key: String,
    /// The upstream's private key in armor, used to build lab revisions.
    upstream_armor: String,
    /// The hub's public key, in armor: the one the proxy must **not**
    /// serve.
    hub_key: String,
    /// The hub's private key, armored: the service boots with it.
    hub_armor: String,
    /// The upstream's `repomd.xml`.
    repomd: Vec<u8>,
    /// The `repomd.xml` signature, made by the upstream's key.
    signature: Vec<u8>,
    /// The upstream's compressed primary.
    primary_gz: Vec<u8>,
    /// The SHA256 of the compressed primary: the name it is requested by.
    primary_sha: String,
}

/// The sha256 of some bytes, in hexadecimal.
fn sha256_of(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The compressed bytes of a document.
fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).expect("the gzip writes");
    encoder.finish().expect("the gzip finishes")
}

/// The repository's `proxy` configuration: the upstream, its scopes and the
/// public key the upstream signs with.
fn proxy_of(upstream: &support::lab::Upstream, key: &str) -> Value {
    json!({
        "upstream": {
            "id": "rpm-lab",
            "url": upstream.base(),
            "scopes": ["repodata/", "Packages/"],
            "gpg_key_armor": key,
        },
        "cache": {},
    })
}

/// The lab's deployment.
///
/// The upstream signs its `repomd` with a key that is **not** the hub's:
/// the hub boots with another, and that is why the key case can
/// assert that the one served is not the hub's.
fn the_lab() -> Lab {
    let upstream = support::lab::Upstream::start();
    let upstream_signer =
        MetadataSigner::generate("Upstream <upstream@example.local>").expect("the upstream key");
    let upstream_key = upstream_signer.key_asc().expect("the upstream public key");
    let upstream_armor = upstream_signer
        .to_armor()
        .expect("the upstream private key");
    let hub_signer = MetadataSigner::generate("Hub <hub@example.local>").expect("the hub key");
    let hub_key = hub_signer.key_asc().expect("the hub public key");
    let hub_armor = hub_signer.to_armor().expect("the armored hub key");

    // The upstream's repodata: the document, the primary it declares and the
    // signature that covers it. Its package record binds the RPM bytes to the
    // path that the proxy will serve.
    let package_sha = sha256_of(PACKAGE);
    let package_metadata = yum::RpmMetadata {
        name: "hello-hodei".into(),
        epoch: None,
        version: "1.0.0".into(),
        release: "1.fc40".into(),
        architecture: "x86_64".into(),
        summary: "Synthetic package for proxy verification".into(),
        description: "Synthetic package for proxy verification".into(),
        license: Some("MIT".into()),
        installed_size: PACKAGE.len() as u64,
        build_time: REVISION as u32,
    };
    let package_record = yum::package_record(
        &package_metadata,
        PACKAGE_PATH,
        PACKAGE.len() as u64,
        &package_sha,
    );
    let primary_xml = yum::primary_document(&[&package_record]);
    let primary_gz = gzip(primary_xml.as_bytes());
    let primary_sha = sha256_of(&primary_gz);
    let location = format!("repodata/{primary_sha}-primary.xml.gz");
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &location,
        checksum: &primary_sha,
        size: primary_gz.len() as u64,
        open_checksum: &sha256_of(primary_xml.as_bytes()),
        open_size: primary_xml.len() as u64,
        timestamp: REVISION,
    };
    let repomd = yum::repomd_document(REVISION, &[entry]).into_bytes();
    let signature = upstream_signer
        .sign_detached(&repomd)
        .expect("the upstream signs its repomd");

    upstream.put("repodata/repomd.xml", &repomd, None);
    upstream.put("repodata/repomd.xml.asc", &signature, None);
    upstream.put(&location, &primary_gz, None);
    upstream.put(PACKAGE_PATH, PACKAGE, None);
    // A metadata that the repomd does **not** declare.
    upstream.put("repodata/primary.xml.gz", &primary_gz, None);
    // And a metadata whose name announces a checksum that its bytes do not
    // meet.
    upstream.put(
        &format!("repodata/{}-primary.xml.gz", "cd".repeat(32)),
        b"these bytes are not the ones the name announces",
        None,
    );

    let deployment = Deployment::new();
    let proxy = proxy_of(&upstream, &upstream_key);
    deployment.seed_yum_proxies(
        &[TRUSTED],
        &[
            (LAB, proxy.clone()),
            (OTHER, proxy.clone()),
            (TRUSTED, proxy),
        ],
    );
    Lab {
        deployment,
        upstream,
        upstream_key,
        upstream_armor,
        hub_key,
        hub_armor,
        repomd,
        signature,
        primary_gz,
        primary_sha,
    }
}

/// The service's environment: the lab's upstream is the only network, and
/// the hub boots with a key the lab knows.
fn the_environment(lab: &Lab) -> Vec<(&'static str, String)> {
    vec![
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            format!("127.0.0.1:{};private;http", lab.upstream.port()),
        ),
        ("HODEI_METADATA_SIGNER_ARMOR", lab.hub_armor.clone()),
    ]
}

/// Starts the service with the lab's environment.
fn start(lab: &Lab, extra: &[(&str, &str)]) -> support::Service {
    let environment = the_environment(lab);
    let mut pairs: Vec<(&str, &str)> = environment
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    for (key, value) in extra {
        pairs.push((*key, *value));
    }
    lab.deployment.start(&pairs)
}

fn restart_on(lab: &Lab, port: u16, extra: &[(&str, &str)]) -> support::Service {
    let environment = the_environment(lab);
    let mut pairs: Vec<(&str, &str)> = environment
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    pairs.extend(extra.iter().copied());
    lab.deployment.start_on(port, &pairs)
}

/// A GET request to the repository using an explicit token.
fn get_with_token(lab: &Lab, port: u16, repository: &str, path: &str, token: &str) -> Answer {
    let into = lab.deployment.directory.path().join("response.bin");
    let _ = std::fs::remove_file(&into);
    Curl::call(
        port,
        "GET",
        &format!("/yum/{repository}/{path}"),
        token,
        None,
        None,
        Some(&into),
    )
    .run()
}

/// A GET request to the repository, with the first account's token.
fn get(lab: &Lab, port: u16, repository: &str, path: &str) -> Answer {
    let token = support::token(FIRST_ACCOUNT, "alice");
    get_with_token(lab, port, repository, path, &token)
}

/// A HEAD request to the repository: what is requested is the description.
fn head(port: u16, repository: &str, path: &str) -> Answer {
    let token = support::token(FIRST_ACCOUNT, "alice");
    support::curl_describe(port, &format!("/yum/{repository}/{path}"), &token)
}

/// The catalog seeder.
/// One signed generation of the upstream's repodata.
struct Generation {
    repomd: Vec<u8>,
    signature: Vec<u8>,
    primary_gz: Vec<u8>,
    /// The path the primary is published under (and declared by).
    location: String,
}

/// Builds a generation signed by `signer`. `declared` overrides the location
/// the repomd declares for the primary, to build hostile documents whose
/// signature is nevertheless valid.
fn generation(
    revision: u64,
    timestamp: u64,
    signer: &MetadataSigner,
    declared: Option<&str>,
) -> Generation {
    let primary_xml = yum::primary_document(&[]);
    let primary_gz = gzip(primary_xml.as_bytes());
    let primary_sha = sha256_of(&primary_gz);
    let location = format!("repodata/{primary_sha}-primary.xml.gz");
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: declared.unwrap_or(&location),
        checksum: &primary_sha,
        size: primary_gz.len() as u64,
        open_checksum: &sha256_of(primary_xml.as_bytes()),
        open_size: primary_xml.len() as u64,
        timestamp,
    };
    let repomd = yum::repomd_document(revision, &[entry]).into_bytes();
    let signature = signer.sign_detached(&repomd).expect("the signer signs");
    Generation {
        repomd,
        signature,
        primary_gz,
        location,
    }
}

/// Publishes a generation in the lab's upstream.
fn publish(lab: &Lab, generation: &Generation) {
    lab.upstream
        .put("repodata/repomd.xml", &generation.repomd, None);
    lab.upstream
        .put("repodata/repomd.xml.asc", &generation.signature, None);
    lab.upstream
        .put(&generation.location, &generation.primary_gz, None);
}

/// Publishes the lab's original generation again.
fn republish_original(lab: &Lab) {
    lab.upstream.put("repodata/repomd.xml", &lab.repomd, None);
    lab.upstream
        .put("repodata/repomd.xml.asc", &lab.signature, None);
}

fn upstream_signer(lab: &Lab) -> MetadataSigner {
    MetadataSigner::from_armor(&lab.upstream_armor).expect("the upstream signer loads")
}

fn text(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

fn failed(case: &str, title: &str, why: impl Into<String>) -> LabCase {
    LabCase::new(case, title).failed(why.into())
}

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// AC1: what is served is the upstream's
// ---------------------------------------------------------------------------

#[test]
fn the_proxy_serves_the_repomd_the_signature_and_the_key_of_the_upstream() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    a_case(
        CASE_REPOMD,
        TITLE_REPOMD,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            if repomd.status != 200 {
                return LabCase::new(CASE_REPOMD, TITLE_REPOMD)
                    .failed(format!("the repomd was not served: {}", repomd.status));
            }
            if repomd.body != lab.repomd {
                return LabCase::new(CASE_REPOMD, TITLE_REPOMD)
                    .failed("the repomd served is not the one of the upstream");
            }
            LabCase::new(CASE_REPOMD, TITLE_REPOMD).passed()
        },
    );

    a_case(
        CASE_SIGNATURE,
        TITLE_SIGNATURE,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let signature = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            if signature.status != 200 {
                return LabCase::new(CASE_SIGNATURE, TITLE_SIGNATURE).failed(format!(
                    "the signature was not served: {}",
                    signature.status
                ));
            }
            if signature.body != lab.signature {
                return LabCase::new(CASE_SIGNATURE, TITLE_SIGNATURE)
                    .failed("the signature served is not the one of the upstream");
            }
            LabCase::new(CASE_SIGNATURE, TITLE_SIGNATURE).passed()
        },
    );

    a_case(
        CASE_KEY,
        TITLE_KEY,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let key = get(&lab, port, LAB, "key.asc");
            if key.status != 200 {
                return LabCase::new(CASE_KEY, TITLE_KEY)
                    .failed(format!("the key was not served: {}", key.status));
            }
            let served = String::from_utf8_lossy(&key.body).into_owned();
            if served != lab.upstream_key {
                return LabCase::new(CASE_KEY, TITLE_KEY)
                    .failed("the key served is not the key of the upstream");
            }
            if served == lab.hub_key {
                return LabCase::new(CASE_KEY, TITLE_KEY)
                    .failed("the key served is the key of the hub");
            }
            LabCase::new(CASE_KEY, TITLE_KEY).passed()
        },
    );

    support::stop(&mut service);
}

#[test]
fn the_proxy_serves_the_metadata_of_the_upstream_with_its_checksum() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let path = format!("repodata/{}-primary.xml.gz", lab.primary_sha);

    a_case(
        CASE_METADATA,
        TITLE_METADATA,
        Scope::Product,
        Expectation::Succeeds,
        || {
            // The metadata is served from the committed snapshot: the client
            // asks for the signed repomd first, as dnf does.
            let repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            if repomd.status != 200 {
                return LabCase::new(CASE_METADATA, TITLE_METADATA)
                    .failed(format!("the repomd was not committed: {}", repomd.status));
            }
            let metadata = get(&lab, port, LAB, &path);
            if metadata.status != 200 {
                return LabCase::new(CASE_METADATA, TITLE_METADATA)
                    .failed(format!("the metadata was not served: {}", metadata.status));
            }
            if metadata.body != lab.primary_gz {
                return LabCase::new(CASE_METADATA, TITLE_METADATA)
                    .failed("the metadata served is not the one of the upstream");
            }
            if sha256_of(&metadata.body) != lab.primary_sha {
                return LabCase::new(CASE_METADATA, TITLE_METADATA)
                    .failed("the metadata served does not meet the checksum its name declares");
            }
            // The HEAD declares the asset's real size, not zero.
            let description = head(port, LAB, &path);
            let length = description
                .header("content-length")
                .and_then(|value| value.parse::<usize>().ok());
            if length != Some(lab.primary_gz.len()) {
                return LabCase::new(CASE_METADATA, TITLE_METADATA).failed(format!(
                    "the HEAD of the metadata declared {length:?} bytes, and the asset weighs {}",
                    lab.primary_gz.len()
                ));
            }
            LabCase::new(CASE_METADATA, TITLE_METADATA).passed()
        },
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC2: the checksum and the generation
// ---------------------------------------------------------------------------

#[test]
fn a_signed_rollback_is_rejected_after_restart_and_keeps_the_new_snapshot() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let primary_xml = yum::primary_document(&[]);
    let open_sha = sha256_of(primary_xml.as_bytes());
    let location = format!("repodata/{}-primary.xml.gz", lab.primary_sha);
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &location,
        checksum: &lab.primary_sha,
        size: lab.primary_gz.len() as u64,
        open_checksum: &open_sha,
        open_size: primary_xml.len() as u64,
        timestamp: REVISION + 1,
    };
    let advanced_repomd = yum::repomd_document(REVISION + 1, &[entry]).into_bytes();
    let signer =
        MetadataSigner::from_armor(&lab.upstream_armor).expect("the upstream signer loads");
    let advanced_signature = signer
        .sign_detached(&advanced_repomd)
        .expect("the upstream signs the advanced revision");

    a_case(
        CASE_ROLLBACK,
        TITLE_ROLLBACK,
        Scope::Product,
        Expectation::Refused,
        || {
            let first = get(&lab, port, LAB, "repodata/repomd.xml");
            if first.status != 200 || first.body != lab.repomd {
                return LabCase::new(CASE_ROLLBACK, TITLE_ROLLBACK)
                    .failed("the initial signed snapshot was not committed");
            }
            lab.upstream
                .put("repodata/repomd.xml", &advanced_repomd, None);
            lab.upstream
                .put("repodata/repomd.xml.asc", &advanced_signature, None);
            let advanced = get(&lab, port, LAB, "repodata/repomd.xml");
            if advanced.status != 200 || advanced.body != advanced_repomd {
                return LabCase::new(CASE_ROLLBACK, TITLE_ROLLBACK)
                    .failed("the higher signed revision was not committed");
            }

            support::stop(&mut service);
            let mut restarted = restart_on(&lab, port, &[]);
            lab.upstream.put("repodata/repomd.xml", &lab.repomd, None);
            lab.upstream
                .put("repodata/repomd.xml.asc", &lab.signature, None);
            let rollback = get(&lab, port, LAB, "repodata/repomd.xml");
            let retained_signature = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            support::stop(&mut restarted);
            if rollback.status != 502
                || !String::from_utf8_lossy(&rollback.body).contains("E_RPM_ROLLBACK")
            {
                return LabCase::new(CASE_ROLLBACK, TITLE_ROLLBACK).failed(format!(
                    "the lower signed revision answered {}, and it has to answer 502",
                    rollback.status
                ));
            }
            if retained_signature.status != 200 || retained_signature.body != advanced_signature {
                return LabCase::new(CASE_ROLLBACK, TITLE_ROLLBACK)
                    .failed("the committed higher snapshot was not preserved after restart");
            }
            LabCase::new(CASE_ROLLBACK, TITLE_ROLLBACK)
                .refused("the rollback was rejected and the higher snapshot remained served")
        },
    );
    support::stop(&mut service);
}

#[test]
fn a_partial_metadata_refresh_keeps_the_previous_snapshot_after_restart() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let next_primary_xml = yum::primary_document(&[]);
    let next_primary_gz = gzip(next_primary_xml.as_bytes());
    let next_primary_sha = sha256_of(&next_primary_gz);
    let next_location = format!("repodata/{next_primary_sha}-primary.xml.gz");
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &next_location,
        checksum: &next_primary_sha,
        size: next_primary_gz.len() as u64,
        open_checksum: &sha256_of(next_primary_xml.as_bytes()),
        open_size: next_primary_xml.len() as u64,
        timestamp: REVISION + 1,
    };
    let next_repomd = yum::repomd_document(REVISION + 1, &[entry]).into_bytes();
    let signer =
        MetadataSigner::from_armor(&lab.upstream_armor).expect("the upstream signer loads");
    let next_signature = signer
        .sign_detached(&next_repomd)
        .expect("the upstream signs the next revision");
    lab.upstream
        .put(&next_location, b"truncated primary metadata", None);

    a_case(
        CASE_PARTIAL,
        TITLE_PARTIAL,
        Scope::Product,
        Expectation::Refused,
        || {
            let first = get(&lab, port, LAB, "repodata/repomd.xml");
            if first.status != 200 || first.body != lab.repomd {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL)
                    .failed("the initial signed snapshot was not committed");
            }
            lab.upstream.put("repodata/repomd.xml", &next_repomd, None);
            lab.upstream
                .put("repodata/repomd.xml.asc", &next_signature, None);

            let partial = get(&lab, port, LAB, "repodata/repomd.xml");
            let diagnostic = String::from_utf8_lossy(&partial.body);
            if partial.status != 502 || !diagnostic.contains("checksum") {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL).failed(format!(
                    "the incomplete signed generation answered {} without a checksum diagnostic: {diagnostic}",
                    partial.status
                ));
            }
            let requests_after_failure = lab.upstream.total();

            support::stop(&mut service);
            let mut offline = restart_on(&lab, port, &[("HODEI_PROXY__OFFLINE", "true")]);
            let cached_repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            let cached_signature = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            let old_primary_path = format!("repodata/{}-primary.xml.gz", lab.primary_sha);
            let cached_primary = get(&lab, port, LAB, &old_primary_path);
            support::stop(&mut offline);

            if cached_repomd.status != 200 || cached_repomd.body != lab.repomd {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL)
                    .failed("offline did not serve the previously committed repomd");
            }
            if cached_signature.status != 200 || cached_signature.body != lab.signature {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL)
                    .failed("offline did not serve the signature for the previous repomd");
            }
            if cached_primary.status != 200 || cached_primary.body != lab.primary_gz {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL)
                    .failed("offline did not serve the primary from the previous generation");
            }
            if lab.upstream.total() != requests_after_failure {
                return LabCase::new(CASE_PARTIAL, TITLE_PARTIAL)
                    .failed("offline contacted the upstream after the partial refresh");
            }
            LabCase::new(CASE_PARTIAL, TITLE_PARTIAL).refused(
                "the partial refresh was rejected and the previous snapshot remained coherent",
            )
        },
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC2/AC3: durable snapshots
// ---------------------------------------------------------------------------

#[test]
fn the_same_revision_with_another_repomd_is_equivocation_and_keeps_the_snapshot() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let forked = generation(REVISION, REVISION + 99, &upstream_signer(&lab), None);

    a_case(
        CASE_EQUIVOCATION,
        TITLE_EQUIVOCATION,
        Scope::Product,
        Expectation::Refused,
        || {
            let first = get(&lab, port, LAB, "repodata/repomd.xml");
            if first.status != 200 || first.body != lab.repomd {
                return failed(
                    CASE_EQUIVOCATION,
                    TITLE_EQUIVOCATION,
                    "the first generation was not committed",
                );
            }
            publish(&lab, &forked);
            let refused = get(&lab, port, LAB, "repodata/repomd.xml");
            if refused.status != 502 || !text(&refused).contains("E_RPM_EQUIVOCATION") {
                return failed(
                    CASE_EQUIVOCATION,
                    TITLE_EQUIVOCATION,
                    format!("the fork answered {} / {}", refused.status, text(&refused)),
                );
            }
            // The previous snapshot is what is served, not the fork's.
            let signature = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            if signature.status != 200 || signature.body != lab.signature {
                return failed(
                    CASE_EQUIVOCATION,
                    TITLE_EQUIVOCATION,
                    "the previous snapshot was not preserved",
                );
            }
            // The fork is refused again after a restart: the mark is durable.
            support::stop(&mut service);
            let mut restarted = restart_on(&lab, port, &[]);
            let again = get(&lab, port, LAB, "repodata/repomd.xml");
            republish_original(&lab);
            let healed = get(&lab, port, LAB, "repodata/repomd.xml");
            support::stop(&mut restarted);
            if again.status != 502 {
                return failed(
                    CASE_EQUIVOCATION,
                    TITLE_EQUIVOCATION,
                    format!("after restart the fork answered {}", again.status),
                );
            }
            if healed.status != 200 || healed.body != lab.repomd {
                return failed(
                    CASE_EQUIVOCATION,
                    TITLE_EQUIVOCATION,
                    "the genuine generation was not served again",
                );
            }
            LabCase::new(CASE_EQUIVOCATION, TITLE_EQUIVOCATION)
                .refused("the fork was refused with E_RPM_EQUIVOCATION before and after restart")
        },
    );
    support::stop(&mut service);
}

#[test]
fn an_invalid_repomd_signature_is_refused_and_keeps_the_previous_snapshot() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let attacker = MetadataSigner::generate("Attacker <attacker@example.local>").expect("a key");
    let forged = generation(REVISION + 1, REVISION + 1, &attacker, None);
    let tampered = generation(REVISION + 2, REVISION + 2, &upstream_signer(&lab), None);

    a_case(
        CASE_BADSIG,
        TITLE_BADSIG,
        Scope::Product,
        Expectation::Refused,
        || {
            // Nothing committed yet: a repomd that is not signed by the pinned
            // key creates no snapshot and nothing is served.
            publish(&lab, &forged);
            let cold = get(&lab, port, LAB, "repodata/repomd.xml");
            let cold_signature = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            if cold.status != 502
                || !text(&cold).contains("E_RPM_SIGNATURE")
                || cold_signature.status != 502
            {
                return failed(
                    CASE_BADSIG,
                    TITLE_BADSIG,
                    format!(
                        "a forged first generation answered {} / {}",
                        cold.status,
                        text(&cold)
                    ),
                );
            }
            republish_original(&lab);
            let genuine = get(&lab, port, LAB, "repodata/repomd.xml");
            if genuine.status != 200 || genuine.body != lab.repomd {
                return failed(
                    CASE_BADSIG,
                    TITLE_BADSIG,
                    "the genuine generation was not committed",
                );
            }
            // A newer revision signed by someone else.
            publish(&lab, &forged);
            let forged_answer = get(&lab, port, LAB, "repodata/repomd.xml");
            // A newer revision whose bytes the (valid) old signature does not cover.
            lab.upstream
                .put("repodata/repomd.xml", &tampered.repomd, None);
            lab.upstream
                .put("repodata/repomd.xml.asc", &lab.signature, None);
            let tampered_answer = get(&lab, port, LAB, "repodata/repomd.xml");
            for answer in [&forged_answer, &tampered_answer] {
                if answer.status != 502 || !text(answer).contains("E_RPM_SIGNATURE") {
                    return failed(
                        CASE_BADSIG,
                        TITLE_BADSIG,
                        format!(
                            "an invalid signature answered {} / {}",
                            answer.status,
                            text(answer)
                        ),
                    );
                }
            }
            let kept = get(&lab, port, LAB, "repodata/repomd.xml.asc");
            let primary = get(
                &lab,
                port,
                LAB,
                &format!("repodata/{}-primary.xml.gz", lab.primary_sha),
            );
            if kept.body != lab.signature || primary.status != 200 || primary.body != lab.primary_gz
            {
                return failed(
                    CASE_BADSIG,
                    TITLE_BADSIG,
                    "the previous snapshot was not preserved",
                );
            }
            LabCase::new(CASE_BADSIG, TITLE_BADSIG).refused(
                "forged and tampered generations were refused; the previous snapshot is intact",
            )
        },
    );
    support::stop(&mut service);
}

#[test]
fn signed_metadata_outside_the_scope_is_refused_without_touching_the_network() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let signer = upstream_signer(&lab);
    let origin = lab.upstream.origin();
    let hostile = [
        "../escape-primary.xml.gz".to_string(),
        format!("{origin}/repodata/escape-primary.xml.gz"),
        "repodata/../escape-primary.xml.gz".to_string(),
        "/etc/escape-primary.xml.gz".to_string(),
    ];

    a_case(
        CASE_DECLARED_SCOPE,
        TITLE_DECLARED_SCOPE,
        Scope::Product,
        Expectation::Refused,
        || {
            for (index, location) in hostile.iter().enumerate() {
                let revision = REVISION + 1 + index as u64;
                let hostile = generation(revision, revision, &signer, Some(location));
                publish(&lab, &hostile);
                let answer = get(&lab, port, LAB, "repodata/repomd.xml");
                if answer.status != 502 {
                    return failed(
                        CASE_DECLARED_SCOPE,
                        TITLE_DECLARED_SCOPE,
                        format!(
                            "the declared location {location} answered {}",
                            answer.status
                        ),
                    );
                }
            }
            if lab
                .upstream
                .requests()
                .iter()
                .any(|seen| seen.path.contains("escape"))
            {
                return failed(
                    CASE_DECLARED_SCOPE,
                    TITLE_DECLARED_SCOPE,
                    "the proxy asked the upstream for a location outside its scope",
                );
            }
            // None of them created a snapshot: the genuine one is still accepted.
            republish_original(&lab);
            let genuine = get(&lab, port, LAB, "repodata/repomd.xml");
            if genuine.status != 200 || genuine.body != lab.repomd {
                return failed(
                    CASE_DECLARED_SCOPE,
                    TITLE_DECLARED_SCOPE,
                    "a hostile generation poisoned the mark",
                );
            }
            LabCase::new(CASE_DECLARED_SCOPE, TITLE_DECLARED_SCOPE)
                .refused("declared locations outside the scope were refused and never fetched")
        },
    );
    support::stop(&mut service);
}

#[test]
fn the_second_download_and_offline_use_the_committed_snapshot() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let primary_path = format!("repodata/{}-primary.xml.gz", lab.primary_sha);

    a_case(
        CASE_SECOND,
        TITLE_SECOND,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let first = get(&lab, port, LAB, "repodata/repomd.xml");
            let primary = get(&lab, port, LAB, &primary_path);
            let package = get(&lab, port, LAB, PACKAGE_PATH);
            if first.status != 200
                || primary.status != 200
                || package.status != 200
                || package.body != PACKAGE
            {
                return failed(
                    CASE_SECOND,
                    TITLE_SECOND,
                    "the first download did not complete",
                );
            }
            let primary_hits = lab.upstream.hits(&primary_path);
            let package_hits = lab.upstream.hits(PACKAGE_PATH);
            // The second round: the repomd is re-validated, nothing else is fetched.
            let again = get(&lab, port, LAB, "repodata/repomd.xml");
            let primary_again = get(&lab, port, LAB, &primary_path);
            let package_again = get(&lab, port, LAB, PACKAGE_PATH);
            if again.body != lab.repomd
                || primary_again.body != lab.primary_gz
                || package_again.body != PACKAGE
            {
                return failed(
                    CASE_SECOND,
                    TITLE_SECOND,
                    "the second download is not the committed snapshot",
                );
            }
            if lab.upstream.hits(&primary_path) != primary_hits
                || lab.upstream.hits(PACKAGE_PATH) != package_hits
            {
                return failed(
                    CASE_SECOND,
                    TITLE_SECOND,
                    "the second download fetched metadata or package bytes again",
                );
            }
            // Offline, over a restarted process: the very same snapshot, no network.
            support::stop(&mut service);
            let before = lab.upstream.total();
            let mut offline = restart_on(&lab, port, &[("HODEI_PROXY__OFFLINE", "true")]);
            let answers = [
                get(&lab, port, LAB, "repodata/repomd.xml"),
                get(&lab, port, LAB, "repodata/repomd.xml.asc"),
                get(&lab, port, LAB, &primary_path),
                get(&lab, port, LAB, PACKAGE_PATH),
            ];
            let untouched = lab.upstream.total() == before;
            support::stop(&mut offline);
            if answers.iter().any(|answer| answer.status != 200)
                || answers[0].body != lab.repomd
                || answers[1].body != lab.signature
            {
                return failed(
                    CASE_SECOND,
                    TITLE_SECOND,
                    "offline did not serve the committed snapshot",
                );
            }
            if !untouched {
                return failed(CASE_SECOND, TITLE_SECOND, "offline touched the upstream");
            }
            LabCase::new(CASE_SECOND, TITLE_SECOND).passed()
        },
    );
    support::stop(&mut service);
}

#[test]
fn an_upstream_outage_never_falls_back_to_the_upstream() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let primary_path = format!("repodata/{}-primary.xml.gz", lab.primary_sha);

    a_case(
        CASE_NO_FALLBACK,
        TITLE_NO_FALLBACK,
        Scope::Product,
        Expectation::Refused,
        || {
            if get(&lab, port, LAB, "repodata/repomd.xml").status != 200 {
                return failed(
                    CASE_NO_FALLBACK,
                    TITLE_NO_FALLBACK,
                    "the snapshot was not committed",
                );
            }
            lab.upstream.fail(true);
            // The freshness probe cannot be answered: it is refused, not invented.
            let repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            let before = lab.upstream.total();
            let primary = get(&lab, port, LAB, &primary_path);
            let touched = lab.upstream.total() != before;
            lab.upstream.fail(false);
            if repomd.status != 502 {
                return failed(
                    CASE_NO_FALLBACK,
                    TITLE_NO_FALLBACK,
                    format!(
                        "the repomd answered {} with the upstream down",
                        repomd.status
                    ),
                );
            }
            if primary.status != 200 || primary.body != lab.primary_gz || touched {
                return failed(
                    CASE_NO_FALLBACK,
                    TITLE_NO_FALLBACK,
                    "the primary was not served from the snapshot without the network",
                );
            }
            LabCase::new(CASE_NO_FALLBACK, TITLE_NO_FALLBACK)
                .refused("the repomd was refused with the upstream down and the primary came from the snapshot")
        },
    );
    support::stop(&mut service);
}

#[test]
fn snapshots_and_their_revision_mark_are_isolated_per_repository_and_account() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let newer = generation(REVISION + 7, REVISION + 7, &upstream_signer(&lab), None);
    let stranger = support::token(SECOND_ACCOUNT, "bob");

    a_case(
        CASE_ISOLATION,
        TITLE_ISOLATION,
        Scope::Product,
        Expectation::Refused,
        || {
            publish(&lab, &newer);
            let advanced = get(&lab, port, LAB, "repodata/repomd.xml");
            if advanced.status != 200 || advanced.body != newer.repomd {
                return failed(
                    CASE_ISOLATION,
                    TITLE_ISOLATION,
                    "the newer generation was not committed",
                );
            }
            // The upstream goes back to the older, still validly signed generation.
            republish_original(&lab);
            let rolled_back = get(&lab, port, LAB, "repodata/repomd.xml");
            // Another repository over the same upstream has its own mark.
            let other = get(&lab, port, OTHER, "repodata/repomd.xml");
            let total = lab.upstream.total();
            // Another account does not see the repository, and nothing is fetched.
            let foreign = get_with_token(&lab, port, LAB, "repodata/repomd.xml", &stranger);
            if rolled_back.status != 502 {
                return failed(
                    CASE_ISOLATION,
                    TITLE_ISOLATION,
                    "the rollback in the first repository was not refused",
                );
            }
            if other.status != 200 || other.body != lab.repomd {
                return failed(
                    CASE_ISOLATION,
                    TITLE_ISOLATION,
                    format!("the other repository inherited the mark: {}", other.status),
                );
            }
            if foreign.status != 404 || lab.upstream.total() != total {
                return failed(
                    CASE_ISOLATION,
                    TITLE_ISOLATION,
                    format!("another account answered {}", foreign.status),
                );
            }
            LabCase::new(CASE_ISOLATION, TITLE_ISOLATION)
                .refused("each repository has its own mark and another account cannot reach it")
        },
    );
    support::stop(&mut service);
}

#[test]
fn the_proxy_refuses_the_metadata_that_does_not_match_its_checksum() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let path = format!("repodata/{}-primary.xml.gz", "cd".repeat(32));

    a_case(
        CASE_CORRUPT,
        TITLE_CORRUPT,
        Scope::Product,
        Expectation::Refused,
        || {
            let metadata = get(&lab, port, LAB, &path);
            if metadata.status == 200 {
                return LabCase::new(CASE_CORRUPT, TITLE_CORRUPT)
                    .failed("the metadata that does not meet its checksum was served");
            }
            // The signed repomd does not declare it: it does not exist for this
            // proxy and the upstream is never asked for its bytes.
            if metadata.status != 404 {
                return LabCase::new(CASE_CORRUPT, TITLE_CORRUPT).failed(format!(
                    "the undeclared corrupt metadata answered {}, and it has to answer 404",
                    metadata.status
                ));
            }
            if metadata.body == b"these bytes are not the ones the name announces"
                || lab.upstream.hits(&path) != 0
            {
                return LabCase::new(CASE_CORRUPT, TITLE_CORRUPT)
                    .failed("the corrupt bytes were fetched or served");
            }
            LabCase::new(CASE_CORRUPT, TITLE_CORRUPT).refused(format!(
                "the corrupt metadata was refused with {}",
                metadata.status
            ))
        },
    );

    support::stop(&mut service);
}

#[test]
fn the_proxy_refuses_the_metadata_that_the_repomd_does_not_declare() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    a_case(
        CASE_UNDECLARED,
        TITLE_UNDECLARED,
        Scope::Product,
        Expectation::Refused,
        || {
            // The client requests the repomd first: it is the one that declares.
            let repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            if repomd.status != 200 {
                return LabCase::new(CASE_UNDECLARED, TITLE_UNDECLARED)
                    .failed(format!("the repomd was not served: {}", repomd.status));
            }
            let undeclared = get(&lab, port, LAB, "repodata/primary.xml.gz");
            if undeclared.status != 404 {
                return LabCase::new(CASE_UNDECLARED, TITLE_UNDECLARED).failed(format!(
                    "the metadata that the repomd does not declare answered {}, and it has to answer 404",
                    undeclared.status
                ));
            }
            // And the upstream is not even asked for it.
            if lab.upstream.hits("repodata/primary.xml.gz") != 0 {
                return LabCase::new(CASE_UNDECLARED, TITLE_UNDECLARED)
                    .failed("the upstream was asked for metadata that nobody declares");
            }
            LabCase::new(CASE_UNDECLARED, TITLE_UNDECLARED)
                .refused("the undeclared metadata was refused with 404")
        },
    );

    support::stop(&mut service);
}

#[test]
fn the_proxy_serves_the_package_of_the_upstream() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    a_case(
        CASE_PACKAGE,
        TITLE_PACKAGE,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let repomd = get(&lab, port, LAB, "repodata/repomd.xml");
            if repomd.status != 200 {
                return LabCase::new(CASE_PACKAGE, TITLE_PACKAGE).failed(format!(
                    "the upstream repomd was not committed: {}",
                    repomd.status
                ));
            }
            let package = get(&lab, port, LAB, PACKAGE_PATH);
            if package.status != 200 {
                return LabCase::new(CASE_PACKAGE, TITLE_PACKAGE)
                    .failed(format!("the package was not served: {}", package.status));
            }
            if package.body != PACKAGE {
                return LabCase::new(CASE_PACKAGE, TITLE_PACKAGE)
                    .failed("the package served is not the one of the upstream");
            }
            LabCase::new(CASE_PACKAGE, TITLE_PACKAGE).passed()
        },
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC3: the scope, offline and trust
// ---------------------------------------------------------------------------

#[test]
fn a_path_out_of_the_scope_is_not_served() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    a_case(
        CASE_SCOPE,
        TITLE_SCOPE,
        Scope::Product,
        Expectation::Refused,
        || {
            let outside = get(&lab, port, LAB, "pool/otra-cosa-1.0-1.x86_64.rpm");
            if outside.status != 404 {
                return LabCase::new(CASE_SCOPE, TITLE_SCOPE).failed(format!(
                    "the path out of the scope answered {}, and it has to answer 404",
                    outside.status
                ));
            }
            if lab.upstream.hits("pool/otra-cosa-1.0-1.x86_64.rpm") != 0 {
                return LabCase::new(CASE_SCOPE, TITLE_SCOPE)
                    .failed("the upstream was asked for a path out of the scope");
            }
            LabCase::new(CASE_SCOPE, TITLE_SCOPE).refused("the path out of the scope answered 404")
        },
    );

    support::stop(&mut service);
}

#[test]
fn offline_serves_the_cached_copy_and_not_more() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    // What was already downloaded.
    let first = get(&lab, port, LAB, "repodata/repomd.xml");
    assert_eq!(
        first.status,
        200,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    support::stop(&mut service);
    let before = lab.upstream.total();

    // The whole service without network.
    let mut service = start(&lab, &[("HODEI_PROXY__OFFLINE", "true")]);
    let port = service.port;

    a_case(
        CASE_OFFLINE,
        TITLE_OFFLINE,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let cached = get(&lab, port, LAB, "repodata/repomd.xml");
            if cached.status != 200 {
                return LabCase::new(CASE_OFFLINE, TITLE_OFFLINE)
                    .failed(format!("the cached copy was not served: {}", cached.status));
            }
            if cached.body != lab.repomd {
                return LabCase::new(CASE_OFFLINE, TITLE_OFFLINE)
                    .failed("the cached copy is not the repomd of the upstream");
            }
            if cached.header("x-hodei-cache").as_deref() != Some("offline") {
                return LabCase::new(CASE_OFFLINE, TITLE_OFFLINE).failed(format!(
                    "the cached copy was served without saying that it came from the cache: {:?}",
                    cached.header("x-hodei-cache")
                ));
            }
            // A declared package not previously downloaded is unavailable offline.
            let missing = get(&lab, port, LAB, PACKAGE_PATH);
            if missing.status != 503 {
                return LabCase::new(CASE_OFFLINE, TITLE_OFFLINE).failed(format!(
                    "the content that was never downloaded answered {}, and it has to answer 503",
                    missing.status
                ));
            }
            if lab.upstream.total() != before {
                return LabCase::new(CASE_OFFLINE, TITLE_OFFLINE)
                    .failed("the offline service touched the network");
            }
            LabCase::new(CASE_OFFLINE, TITLE_OFFLINE).passed()
        },
    );

    support::stop(&mut service);
}

#[test]
fn the_trust_gate_applies_to_the_proxy_content() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;

    a_case(
        CASE_TRUST,
        TITLE_TRUST,
        Scope::Product,
        Expectation::Refused,
        || {
            let trusted = get(&lab, port, TRUSTED, "repodata/repomd.xml");
            if trusted.status == 200 {
                return LabCase::new(CASE_TRUST, TITLE_TRUST)
                    .failed("the trusted proxy served content that was not granted");
            }
            // Without a grant, the content does not exist for the reader: a 404,
            // not a 403 that would say the repository is there.
            if trusted.status != 404 {
                return LabCase::new(CASE_TRUST, TITLE_TRUST).failed(format!(
                    "the trusted proxy answered {}, and it has to answer 404",
                    trusted.status
                ));
            }
            // The control: the same upstream, the same content and the open channel
            // **does** get served. Without this, the case would not distinguish the
            // gate from a broken proxy.
            let open = get(&lab, port, LAB, "repodata/repomd.xml");
            if open.status != 200 {
                return LabCase::new(CASE_TRUST, TITLE_TRUST)
                    .failed("the open proxy did not serve the same content");
            }
            LabCase::new(CASE_TRUST, TITLE_TRUST)
                .refused("the trusted proxy did not serve the content: 404")
        },
    );

    support::stop(&mut service);
}

#[test]
fn cedar_denial_stops_the_rpm_proxy_before_fetching_upstream() {
    let lab = the_lab();
    let mut service = start(&lab, &[]);
    let port = service.port;
    let denied_token = support::token(FIRST_ACCOUNT, "mallory");

    a_case(
        CASE_PERMISSION,
        TITLE_PERMISSION,
        Scope::Product,
        Expectation::Refused,
        || {
            let requests_before = lab.upstream.total();
            let denied = get_with_token(&lab, port, LAB, "repodata/repomd.xml", &denied_token);
            if denied.status != 403 {
                return LabCase::new(CASE_PERMISSION, TITLE_PERMISSION).failed(format!(
                    "Cedar denial answered {}, and it has to answer 403",
                    denied.status
                ));
            }
            if lab.upstream.total() != requests_before {
                return LabCase::new(CASE_PERMISSION, TITLE_PERMISSION)
                    .failed("the RPM proxy contacted the upstream before Cedar granted access");
            }
            LabCase::new(CASE_PERMISSION, TITLE_PERMISSION)
                .refused("Cedar denied the request before any upstream access")
        },
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// HSP-360: the accreditation with the real `dnf` client
// ---------------------------------------------------------------------------

/// The repository the dnf cases run against: a direct proxy over the lab's
/// upstream, on the open channel.
const DNF_LAB: &str = "rpm-dnf";

/// The Fedora image the real client runs in: its own `dnf5` is the client.
const FEDORA_IMAGE: &str = "quay.io/fedora/fedora:latest";

/// The NEVRA the client must report after the install: the identity is
/// conserved end to end.
const DNF_NEVRA: &str = "hello-hodei-1.0.0-1.x86_64";

/// What the installed package writes: the content that proves the install.
const DNF_GREETING: &str = "accredited through the direct rpm proxy";

/// The real package the dnf cases install, built once.
struct RealRpm {
    /// The package's bytes: a real, installable `.rpm`.
    bytes: Vec<u8>,
    /// The path the upstream publishes it at (and the primary declares).
    path: String,
    /// The first line of the client's `dnf --version`.
    dnf_version: String,
}

static REAL_RPM: OnceLock<Option<RealRpm>> = OnceLock::new();

/// The real client: the `dnf5` of a Fedora container and a real package
/// built with `rpmbuild` inside it.
///
/// Without podman, without the image, or without a build that succeeds,
/// there is **no client**: the cases stay `NOT_RUN` in the report and
/// nothing is accredited.
fn the_real_rpm() -> Option<&'static RealRpm> {
    REAL_RPM
        .get_or_init(|| match build_the_real_rpm() {
            Ok(rpm) => Some(rpm),
            Err(error) => {
                eprintln!("NOT_RUN: no real dnf client: {error}");
                None
            }
        })
        .as_ref()
}

/// Builds the real package and records the client's version.
fn build_the_real_rpm() -> Result<RealRpm, String> {
    let podman_works = Command::new("podman")
        .args(["--version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !podman_works {
        return Err("podman is not installed".to_string());
    }
    let image_present = Command::new("podman")
        .args(["image", "exists", FEDORA_IMAGE])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !image_present {
        return Err(format!(
            "the image {FEDORA_IMAGE} is not local: pull it before accrediting"
        ));
    }

    let work = tempfile::tempdir().map_err(|error| format!("a temp dir: {error}"))?;
    std::fs::write(
        work.path().join("hello-hodei.spec"),
        build_real_rpm_spec("hello-hodei", "1.0.0", "1", DNF_GREETING),
    )
    .map_err(|error| format!("the spec: {error}"))?;
    let output = dnf_container_run(
        work.path(),
        concat!(
            "set -euo pipefail\n",
            // The version is recorded, never measured: a dead pipe here must
            // not fail a build that has nothing to do with it.
            "dnf --version > /tmp/dnf-version.log 2>&1 || true\n",
            "head -n 1 /tmp/dnf-version.log\n",
            "rpm -q rpm-build >/dev/null 2>&1 || dnf -y -q install rpm-build\n",
            "mkdir -p /root/rpmbuild/SPECS /root/rpmbuild/RPMS\n",
            "rpmbuild -bb /work/hello-hodei.spec >/dev/null\n",
            "cp /root/rpmbuild/RPMS/*/*.rpm /work/\n",
        ),
    );
    if !output.status.success() {
        return Err(format!(
            "the rpm build failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let dnf_version = stdout
        .lines()
        .next()
        .unwrap_or("unknown")
        .trim()
        .to_string();
    let bytes = std::fs::read(work.path().join(format!("{DNF_NEVRA}.rpm")))
        .map_err(|error| format!("the built rpm: {error}"))?;
    Ok(RealRpm {
        bytes,
        path: format!("Packages/{DNF_NEVRA}.rpm"),
        dnf_version,
    })
}

/// The real package, **signed by a key the client never trusts**: the
/// signature rides the RPM header, so the bytes change and the NEVRA does
/// not. What the unauthorized-signature case needs: a package that is
/// whole and installable, and that only the signature check refuses.
static SIGNED_RPM: OnceLock<Option<RealRpm>> = OnceLock::new();

/// Signs the real package with the attacker's key, inside the container.
///
/// Without a signature that lands, there is **no signed package**: the
/// unauthorized-signature case stays `NOT_RUN` in the report and nothing is
/// accredited from it. An unsigned package still carries the unsigned
/// negative case of its own.
fn the_signed_real_rpm(unsigned: &'static RealRpm) -> Option<&'static RealRpm> {
    SIGNED_RPM
        .get_or_init(|| match build_the_signed_real_rpm(unsigned) {
            Ok(rpm) => Some(rpm),
            Err(error) => {
                eprintln!("NOT_RUN: no unauthorized-signed rpm: {error}");
                None
            }
        })
        .as_ref()
}

/// Signs the built package inside one Fedora container: installs
/// `rpm-sign`, generates an attacker GPG key (no passphrase) and signs with
/// `rpmsign`. Everything the script proves on the wire, Rust re-checks on
/// the **bytes**: the identity survives the signing (the refusal, when it
/// comes, has to come at the signature, never at a broken package) and the
/// signature header now carries an OpenPGP signature tag the unsigned
/// package cannot have.
fn build_the_signed_real_rpm(unsigned: &RealRpm) -> Result<RealRpm, String> {
    let work = tempfile::tempdir().map_err(|error| format!("a temp dir: {error}"))?;
    std::fs::write(
        work.path().join(format!("{DNF_NEVRA}.rpm")),
        &unsigned.bytes,
    )
    .map_err(|error| format!("the unsigned rpm: {error}"))?;
    let output = dnf_container_run(
        work.path(),
        &format!(
            concat!(
                "set -euo pipefail\n",
                "rpm -q rpm-sign >/dev/null 2>&1 || dnf -y -q install rpm-sign\n",
                "cat > /work/attacker-keygen.txt <<'KEYEOF'\n",
                "Key-Type: RSA\n",
                "Key-Length: 2048\n",
                "Name-Real: Unauthorized Signer\n",
                "Name-Email: attacker@example.local\n",
                "Expire-Date: 0\n",
                "%no-protection\n",
                "%commit\n",
                "KEYEOF\n",
                "gpg --batch --gen-key /work/attacker-keygen.txt\n",
                "cp /work/{nevra}.rpm /work/to-sign.rpm\n",
                "rpmsign --addsign \\\n",
                "  --define '_gpg_name Unauthorized Signer' \\\n",
                "  /work/to-sign.rpm >/work/rpmsign.log 2>&1 || {{ cat /work/rpmsign.log; exit 20; }}\n",
                "rpm -qp /work/to-sign.rpm --qf 'SIGNED %{{NAME}}-%{{VERSION}}-%{{RELEASE}}.%{{ARCH}}\\n'\n",
                "cp /work/to-sign.rpm /work/{nevra}-signed.rpm\n",
            ),
            nevra = DNF_NEVRA,
        ),
    );
    if !output.status.success() {
        return Err(format!(
            "the rpm signing failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !stdout.contains(&format!("SIGNED {DNF_NEVRA}")) {
        return Err(format!(
            "the signed rpm does not carry the declared identity: {}",
            stdout.trim()
        ));
    }
    let bytes = std::fs::read(work.path().join(format!("{DNF_NEVRA}-signed.rpm")))
        .map_err(|error| format!("the signed rpm: {error}"))?;
    // The signature header: the container of the per-package signatures.
    // The unsigned build carries only digest tags there (SHA256, MD5, size);
    // after `rpmsign --addsign` an OpenPGP signature tag has to be among
    // them (DSA 267, RSA 268, PGP 1002, GPG 1003).
    if !has_openpgp_signature_tag(&bytes) {
        return Err(
            "the signed rpm carries no OpenPGP signature tag in its signature header".to_string(),
        );
    }
    // The identity survives the signing: the NEVRA is the one the metadata
    // will declare, so a client refusal can only come from the signature.
    let metadata = yum::parse_rpm(&bytes)
        .map_err(|error| format!("the signed rpm does not parse: {error}"))?;
    let nevra = format!(
        "{}-{}-{}.{}",
        metadata.name, metadata.version, metadata.release, metadata.architecture
    );
    if nevra != DNF_NEVRA {
        return Err(format!(
            "the signed rpm changed identity: {nevra} is not {DNF_NEVRA}"
        ));
    }
    Ok(RealRpm {
        bytes,
        path: unsigned.path.clone(),
        dnf_version: unsigned.dnf_version.clone(),
    })
}

/// Whether the RPM's signature header holds an OpenPGP signature tag.
///
/// The grammar is the one `yum::parse_rpm` reads: the 96-byte lead, then the
/// signature header (magic `8e ad e8`, a count of 16-byte index entries and
/// a store). Only the tags matter here, not the store.
fn has_openpgp_signature_tag(bytes: &[u8]) -> bool {
    const OPENPGP_SIGNATURE_TAGS: [i32; 4] = [267, 268, 1002, 1003];
    let at = 96;
    if bytes.len() < at + 16 || bytes[at] != 0x8e || bytes[at + 1] != 0xad || bytes[at + 2] != 0xe8
    {
        return false;
    }
    let count = u32::from_be_bytes(bytes[at + 8..at + 12].try_into().expect("four bytes")) as usize;
    let index_end = at
        .saturating_add(16)
        .saturating_add(count.saturating_mul(16));
    if index_end > bytes.len() {
        return false;
    }
    (0..count).any(|i| {
        let p = at + 16 + i * 16;
        let tag = i32::from_be_bytes(bytes[p..p + 4].try_into().expect("four bytes"));
        OPENPGP_SIGNATURE_TAGS.contains(&tag)
    })
}

/// The spec of the real package: `rpmbuild` requires it well formed.
fn build_real_rpm_spec(name: &str, version: &str, release: &str, greeting: &str) -> String {
    format!(
        concat!(
            "Name: {name}\n",
            "Version: {version}\n",
            "Release: {release}\n",
            "Summary: Real test RPM {name}\n",
            "License: MIT\n",
            "BuildRoot: %{{_tmppath}}/{name}-root\n",
            "%description\n",
            "Installed through the real dnf client against Hodei RPM proxy.\n",
            "%install\n",
            "mkdir -p %{{buildroot}}/usr/share/{name}\n",
            "printf '%s\\n' '{greeting}' > %{{buildroot}}/usr/share/{name}/greeting.txt\n",
            "%files\n",
            "/usr/share/{name}/greeting.txt\n",
        ),
        name = name,
        version = version,
        release = release,
        greeting = greeting,
    )
}

/// Runs one Fedora container that talks to the lab over the host network.
/// `--rm` destroys it when the script ends: the lab leaves nothing behind.
fn dnf_container_run(work: &Path, script: &str) -> std::process::Output {
    Command::new("podman")
        .arg("run")
        .arg("--rm")
        .arg("--network=host")
        .arg("-v")
        .arg(format!("{}:/work:z", work.display()))
        .arg(FEDORA_IMAGE)
        .arg("bash")
        .arg("-c")
        .arg(script)
        .output()
        .expect("the container runs")
}

/// The lab of the dnf cases: the shape of `the_lab`, with a **real**
/// package where the synthetic bytes stand. `published_package` is what the
/// upstream answers at the package's path: the real bytes, or tampered ones
/// for the case that has to fail closed.
struct DnfLab {
    deployment: Deployment,
    upstream: support::lab::Upstream,
    hub_armor: String,
    /// The sha256 the committed primary declares for the package.
    package_sha: String,
}

/// The dnf lab, over one upstream generation signed by the upstream's key.
fn the_dnf_lab(rpm: &'static RealRpm, published_package: &[u8]) -> DnfLab {
    let upstream = support::lab::Upstream::start();
    let upstream_signer =
        MetadataSigner::generate("Upstream <upstream@example.local>").expect("the upstream key");
    let upstream_key = upstream_signer.key_asc().expect("the upstream public key");
    let hub_signer = MetadataSigner::generate("Hub <hub@example.local>").expect("the hub key");
    let hub_armor = hub_signer.to_armor().expect("the armored hub key");

    // The metadata declares the **real** package, whatever the upstream
    // answers with at its path.
    let package_sha = sha256_of(&rpm.bytes);
    let metadata = yum::parse_rpm(&rpm.bytes).expect("the real rpm parses");
    let record = yum::package_record(&metadata, &rpm.path, rpm.bytes.len() as u64, &package_sha);
    let primary_xml = yum::primary_document(&[&record]);
    let primary_gz = gzip(primary_xml.as_bytes());
    let primary_sha = sha256_of(&primary_gz);
    let location = yum::primary_location(&primary_sha);
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &location,
        checksum: &primary_sha,
        size: primary_gz.len() as u64,
        open_checksum: &sha256_of(primary_xml.as_bytes()),
        open_size: primary_xml.len() as u64,
        timestamp: REVISION,
    };
    let repomd = yum::repomd_document(REVISION, &[entry]).into_bytes();
    let signature = upstream_signer
        .sign_detached(&repomd)
        .expect("the upstream signs its repomd");

    upstream.put("repodata/repomd.xml", &repomd, None);
    upstream.put("repodata/repomd.xml.asc", &signature, None);
    upstream.put(&location, &primary_gz, None);
    upstream.put(&rpm.path, published_package, None);

    let deployment = Deployment::new();
    let proxy = proxy_of(&upstream, &upstream_key);
    deployment.seed_yum_proxies(&[], &[(DNF_LAB, proxy)]);
    DnfLab {
        deployment,
        upstream,
        hub_armor,
        package_sha,
    }
}

/// The service's environment for the dnf lab: the lab's upstream is the only
/// network, and the hub boots with a key the lab knows.
fn the_dnf_environment(lab: &DnfLab) -> Vec<(&'static str, String)> {
    vec![
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            format!("127.0.0.1:{};private;http", lab.upstream.port()),
        ),
        ("HODEI_METADATA_SIGNER_ARMOR", lab.hub_armor.clone()),
    ]
}

/// Starts the service with the dnf lab's environment.
fn start_dnf(lab: &DnfLab, extra: &[(&str, &str)]) -> support::Service {
    let environment = the_dnf_environment(lab);
    let mut pairs: Vec<(&str, &str)> = environment
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    for (key, value) in extra {
        pairs.push((*key, *value));
    }
    lab.deployment.start(&pairs)
}

/// Restarts the service on the same port, with the dnf lab's environment.
fn restart_dnf(lab: &DnfLab, port: u16, extra: &[(&str, &str)]) -> support::Service {
    let environment = the_dnf_environment(lab);
    let mut pairs: Vec<(&str, &str)> = environment
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    pairs.extend(extra.iter().copied());
    lab.deployment.start_on(port, &pairs)
}

/// The `.repo` the client uses: the **direct** proxy, with the upstream's
/// signature checked against the key the proxy itself serves (`key.asc`).
///
/// `gpgcheck=0` is deliberate (REV-05): the repository **metadata** signature
/// is on (`repo_gpgcheck=1`), the individual **package** signature is not a
/// guarantee this suite claims for the server, and the fixture packages are
/// unsigned — with `gpgcheck=1` every install of these labs would refuse.
/// The cases that put the package check on use
/// [`dnf_repo_file_checking_packages`].
fn dnf_repo_file(port: u16) -> String {
    dnf_repo_file_shaped(port, "gpgcheck=0\n")
}

/// The `.repo` for a client whose **policy** demands the individual package
/// signature: `gpgcheck=1`. The metadata check stays exactly as before
/// (`repo_gpgcheck=1` against the key the proxy serves): what turns on is
/// the package check, and it is the **client's** enforcement that the
/// negative cases measure.
fn dnf_repo_file_checking_packages(port: u16) -> String {
    dnf_repo_file_shaped(port, "gpgcheck=1\n")
}

/// The one shape of the lab's `.repo`: the direct proxy, and the package
/// check the caller's policy asks for.
fn dnf_repo_file_shaped(port: u16, gpgcheck: &str) -> String {
    let token = support::token(FIRST_ACCOUNT, "alice");
    format!(
        concat!(
            "[hodei-proxy]\n",
            "name=Hodei rpm proxy lab\n",
            "baseurl=http://alice:{token}@127.0.0.1:{port}/yum/{repository}/\n",
            "enabled=1\n",
            "{gpgcheck}",
            "repo_gpgcheck=1\n",
            "gpgkey=http://alice:{token}@127.0.0.1:{port}/yum/{repository}/key.asc\n",
        ),
        token = token,
        port = port,
        repository = DNF_LAB,
        gpgcheck = gpgcheck,
    )
}

/// One install pass of the real client: a fresh container is an empty client
/// cache, and the script says so before it uses the repo. `-x` leaves in the
/// stderr the trace of the command that failed, if one fails.
fn dnf_install_script(repo: &str) -> String {
    format!(
        concat!(
            "set -euxo pipefail\n",
            // The version is recorded, never measured: a dead pipe here must
            // not fail a pass that has nothing to do with it.
            "dnf --version > /tmp/dnf-version.log 2>&1 || true\n",
            "head -n 1 /tmp/dnf-version.log\n",
            // The container is already empty; the cleanup says it out loud.
            // It is client hygiene, not the measured operation.
            "dnf clean all >/dev/null 2>&1 || true\n",
            "rm -rf /var/cache/libdnf5 /var/cache/dnf\n",
            "cat > /etc/yum.repos.d/hodei-proxy.repo <<'REPOEOF'\n",
            "{repo}",
            "REPOEOF\n",
            "dnf -y --disablerepo='*' --enablerepo='hodei-proxy' makecache\n",
            "dnf -y --disablerepo='*' --enablerepo='hodei-proxy' install hello-hodei\n",
            "rpm -q hello-hodei\n",
            "cat /usr/share/hello-hodei/greeting.txt\n",
        ),
        repo = repo,
    )
}

/// The command the report records for an install pass: what ran, with the
/// client's version and the container it ran in.
fn dnf_command_of(rpm: &RealRpm) -> String {
    format!(
        "bash -c 'dnf --version; dnf clean all; dnf -y --disablerepo=* --enablerepo=hodei-proxy makecache; \
         dnf -y --disablerepo=* --enablerepo=hodei-proxy install hello-hodei; rpm -q hello-hodei' \
         ({} in {})",
        rpm.dnf_version, FEDORA_IMAGE
    )
}

/// Whether one install pass did what it had to do: the container succeeded,
/// the NEVRA is the one the metadata declared, and the greeting is the
/// package's content.
fn dnf_install_holds(output: &std::process::Output) -> Result<(), String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "the client did not install:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if !stdout.contains(DNF_NEVRA) {
        return Err(format!(
            "`rpm -q` did not report the package identity: {}",
            stdout.trim()
        ));
    }
    if !stdout.contains(DNF_GREETING) {
        return Err(format!(
            "the installed package does not carry its content: {}",
            stdout.trim()
        ));
    }
    Ok(())
}

/// One refusal pass of the real client: the metadata check runs first
/// (`makecache` under `repo_gpgcheck=1`, which has to pass), and the
/// install that follows has to die at the package's gpg check. The marker
/// names the guarantee shape that the pass measures. The script marks where
/// the install's own output begins (`{marker}_INSTALL_OUTPUT`): everything
/// before that mark is the metadata phase — which talks about the keys it
/// imports — and the oracle does not scan it.
fn dnf_refusal_script(repo: &str, marker: &str) -> String {
    format!(
        concat!(
            "set -euo pipefail\n",
            "cat > /etc/yum.repos.d/hodei-proxy.repo <<'REPOEOF'\n",
            "{repo}",
            "REPOEOF\n",
            "dnf -y --disablerepo='*' --enablerepo='hodei-proxy' makecache\n",
            "echo {marker}_INSTALL_OUTPUT\n",
            "if dnf -y --disablerepo='*' --enablerepo='hodei-proxy' install hello-hodei ",
            ">/tmp/dnf-install.log 2>&1; then echo {marker}_INSTALL_ACCEPTED; exit 42; fi\n",
            "cat /tmp/dnf-install.log\n",
            "if rpm -q hello-hodei >/dev/null 2>&1; then echo {marker}_INSTALLED_ANYWAY; exit 43; fi\n",
            "echo {marker}_INSTALL_REFUSED\n",
        ),
        repo = repo,
        marker = marker,
    )
}

/// Whether one refusal pass did what it had to do: the script finished (the
/// metadata check passed, or `set -e` would have died earlier), the install
/// was refused, nothing was installed, and the refusal **names the signature
/// check** with the verifier's own vocabulary in the **install's own
/// output** — so a broken download or a broken package cannot pass because
/// the metadata phase talked.
///
/// The scanned text starts at the mark the script writes once the metadata
/// check is done (`{marker}_INSTALL_OUTPUT`), so it covers only what the
/// install itself wrote: the metadata phase — whose `makecache` routinely
/// says `Importing OpenPGP key 0x...` under `repo_gpgcheck=1` — is before
/// the mark and is not scanned. Without the mark the oracle fails rather
/// than scan a text it cannot attribute.
///
/// The signals are the verifier's own, and only its: `gpg` (dnf4's
/// `GPG check FAILED`, the `gpgcheck` policy talking), `signature` (dnf5's
/// `Transaction failed: Signature verification failed.`, librpm's
/// `Header ... Signature, key ID ...: NOKEY`), `nokey` (librpm's NOKEY
/// status), `not signed` (dnf5's `The package is not signed.`, dnf4's
/// `Package ... is not signed`) and `openpgp` (dnf5's `OpenPGP check for
/// package ... has failed`). A generic `key` is **not** a signal (HSP-419):
/// keyrings, cache keys and rpmdb failures mention a key without any
/// signature check being exercised, and accepting them is how the refusal
/// could pass for the wrong reason.
fn dnf_refusal_holds(output: &std::process::Output, marker: &str) -> Result<(), String> {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        return Err(format!(
            "the container did not finish the refusal script:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if !stdout.contains(&format!("{marker}_INSTALL_REFUSED")) {
        return Err(format!("the client did not fail closed: {}", stdout.trim()));
    }
    let Some((_, install_output)) = stdout.split_once(&format!("{marker}_INSTALL_OUTPUT")) else {
        return Err(format!(
            "the script did not mark where the install's own output begins: {}",
            stdout.trim()
        ));
    };
    let lowered = install_output.to_lowercase();
    let names_the_signature_check = ["gpg", "signature", "nokey", "not signed", "openpgp"]
        .iter()
        .any(|needle| lowered.contains(needle));
    if !names_the_signature_check {
        return Err(format!(
            "the refusal does not name the signature check: {}",
            stdout.trim()
        ));
    }
    Ok(())
}

/// The oracle's own contract, without the lab: the real refusals of dnf5 name
/// the signature check in the **install's own output**, while the metadata
/// phase's talk about the keys it imports is not a refusal, a failure that
/// only mentions a generic `key` is not one either, and neither may pass as
/// a signature refusal (HSP-419, goldfish review P2).
#[test]
fn a_refusal_that_only_names_a_generic_key_is_not_a_signature_refusal() {
    use std::os::unix::process::ExitStatusExt as _;

    // A finished run (`set -e` did not die) whose stdout is the given text.
    let finished = |stdout: &str| std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    };

    // What the metadata phase prints before the install runs: under
    // `repo_gpgcheck=1` it imports the repository's key, and it says so.
    let metadata_phase = concat!(
        "Updating and loading repositories:\n",
        "Repositories loaded.\n",
        "Importing OpenPGP key 0x4db2a1f0:\n",
        " Key imported successfully.\n",
    );

    // The real refusals of dnf5: the transaction dies at the package's
    // OpenPGP check and the client names the verifier — in the install's own
    // output, after the mark, despite the metadata phase's OpenPGP talk.
    let unsigned_refusal = format!(
        "{metadata_phase}\
         UNSIGNED_INSTALL_OUTPUT\n\
         Transaction failed: Signature verification failed.\n\
         OpenPGP check for package \"hello-hodei-1.0.0-1.x86_64\" \
         (/var/cache/libdnf5/hodei-proxy/packages/hello-hodei-1.0.0-1.x86_64.rpm) \
         from repo \"hodei-proxy\" has failed: The package is not signed.\n\
         UNSIGNED_INSTALL_REFUSED\n"
    );
    let unauthorized_refusal = format!(
        "{metadata_phase}\
         UNAUTHORIZED_INSTALL_OUTPUT\n\
         Transaction failed: Signature verification failed.\n\
         OpenPGP check for package \"hello-hodei-1.0.0-1.x86_64\" \
         (/var/cache/libdnf5/hodei-proxy/packages/hello-hodei-1.0.0-1.x86_64.rpm) \
         from repo \"hodei-proxy\" has failed: No corresponding key was found.\n\
         UNAUTHORIZED_INSTALL_REFUSED\n"
    );
    for (name, refusal) in [
        ("UNSIGNED", unsigned_refusal),
        ("UNAUTHORIZED", unauthorized_refusal),
    ] {
        assert!(
            dnf_refusal_holds(&finished(&refusal), name).is_ok(),
            "the oracle rejected the real {name}-package refusal of dnf5:\n{refusal}"
        );
    }

    // A failure that only names a generic `key` — here a keyring the
    // transaction cannot open — is not a signature refusal, and the oracle
    // must not accept it as one (HSP-419).
    let generic_key_failure = concat!(
        "error: cannot open the rpmdb keyring for the transaction: permission denied\n",
        "UNSIGNED_INSTALL_REFUSED\n",
    );
    assert!(
        dnf_refusal_holds(&finished(generic_key_failure), "UNSIGNED").is_err(),
        "the oracle accepted a generic-key failure as a signature refusal:\n{generic_key_failure}"
    );

    // The metadata phase's OpenPGP talk is not the install's refusal: a run
    // whose `makecache` imports the repository key while the install itself
    // dies for a generic reason (a broken download) must NOT count as a
    // signature refusal (goldfish review P2).
    let metadata_talk_then_generic_failure = format!(
        "{metadata_phase}\
         UNSIGNED_INSTALL_OUTPUT\n\
         Downloading packages:\n\
         Curl error (28): Operation timed out\n\
         Error: Downloading packages failed\n\
         UNSIGNED_INSTALL_REFUSED\n"
    );
    assert!(
        dnf_refusal_holds(&finished(&metadata_talk_then_generic_failure), "UNSIGNED").is_err(),
        "the oracle counted the metadata phase's OpenPGP talk as a signature refusal:\n{}",
        metadata_talk_then_generic_failure
    );
}

#[test]
fn a_real_dnf_client_installs_through_the_direct_proxy_and_again_offline() {
    let Some(rpm) = the_real_rpm() else {
        return;
    };
    let lab = the_dnf_lab(rpm, &rpm.bytes);
    let mut service = start_dnf(&lab, &[]);
    let port = service.port;
    let repo = dnf_repo_file(port);

    a_case(
        CASE_DNF_INSTALL,
        TITLE_DNF_INSTALL,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let scratch = tempfile::tempdir().expect("a scratch dir");
            let output = dnf_container_run(scratch.path(), &dnf_install_script(&repo));
            if let Err(cause) = dnf_install_holds(&output) {
                return LabCase::new(CASE_DNF_INSTALL, TITLE_DNF_INSTALL)
                    .command(&dnf_command_of(rpm))
                    .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                    .sha256(&lab.package_sha)
                    .failed(cause);
            }
            // The install is real: the proxy fetched the package from its
            // upstream and served it with the checksum the primary declares.
            if lab.upstream.hits(&rpm.path) == 0 {
                return LabCase::new(CASE_DNF_INSTALL, TITLE_DNF_INSTALL)
                    .command(&dnf_command_of(rpm))
                    .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                    .sha256(&lab.package_sha)
                    .failed("the upstream was never asked for the package");
            }
            LabCase::new(CASE_DNF_INSTALL, TITLE_DNF_INSTALL)
                .command(&dnf_command_of(rpm))
                .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                .sha256(&lab.package_sha)
                .passed()
        },
    );

    // The second pass: the client's cache starts empty, the upstream is
    // blocked, and the whole install comes from the proxy's committed
    // snapshot. Any contact with the upstream would fail the pass.
    support::stop(&mut service);
    let before = lab.upstream.total();
    lab.upstream.fail(true);
    let mut offline = restart_dnf(&lab, port, &[("HODEI_PROXY__OFFLINE", "true")]);

    a_case(
        CASE_DNF_OFFLINE,
        TITLE_DNF_OFFLINE,
        Scope::Product,
        Expectation::Succeeds,
        || {
            let untouched = lab.upstream.total() == before;
            let scratch = tempfile::tempdir().expect("a scratch dir");
            let output = dnf_container_run(scratch.path(), &dnf_install_script(&repo));
            let touched = lab.upstream.total() != before;
            if let Err(cause) = dnf_install_holds(&output) {
                return LabCase::new(CASE_DNF_OFFLINE, TITLE_DNF_OFFLINE)
                    .command(&dnf_command_of(rpm))
                    .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                    .sha256(&lab.package_sha)
                    .failed(cause);
            }
            if !untouched || touched {
                return LabCase::new(CASE_DNF_OFFLINE, TITLE_DNF_OFFLINE)
                    .command(&dnf_command_of(rpm))
                    .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                    .sha256(&lab.package_sha)
                    .failed("the blocked upstream was contacted during the offline install");
            }
            LabCase::new(CASE_DNF_OFFLINE, TITLE_DNF_OFFLINE)
                .command(&dnf_command_of(rpm))
                .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                .sha256(&lab.package_sha)
                .passed()
        },
    );

    support::stop(&mut offline);
}

#[test]
fn tampered_package_content_fails_closed_for_a_real_dnf_client() {
    let Some(rpm) = the_real_rpm() else {
        return;
    };
    // The metadata is valid and signed; what the upstream answers at the
    // package's path is not the package the primary declares.
    let tampered: &[u8] =
        b"a tampered rpm: these bytes do not meet the checksum the primary declares";
    let lab = the_dnf_lab(rpm, tampered);
    let mut service = start_dnf(&lab, &[]);
    let port = service.port;
    let repo = dnf_repo_file(port);

    a_case(
        CASE_DNF_TAMPER,
        TITLE_DNF_TAMPER,
        Scope::Product,
        Expectation::Refused,
        || {
            let script = format!(
                concat!(
                    "set -euo pipefail\n",
                    "cat > /etc/yum.repos.d/hodei-proxy.repo <<'REPOEOF'\n",
                    "{repo}",
                    "REPOEOF\n",
                    "dnf -y --disablerepo='*' --enablerepo='hodei-proxy' makecache\n",
                    "if dnf -y --disablerepo='*' --enablerepo='hodei-proxy' install hello-hodei ",
                    ">/tmp/dnf-install.log 2>&1; then echo TAMPERED_INSTALL_ACCEPTED; exit 42; fi\n",
                    "cat /tmp/dnf-install.log\n",
                    "if rpm -q hello-hodei >/dev/null 2>&1; then echo TAMPERED_INSTALLED_ANYWAY; exit 43; fi\n",
                    "echo TAMPERED_INSTALL_REFUSED\n",
                ),
                repo = repo,
            );
            let output =
                dnf_container_run(tempfile::tempdir().expect("a scratch dir").path(), &script);
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let evidence = |result: LabCase| {
                result
                    .command(&format!(
                        "bash -c 'dnf -y --disablerepo=* --enablerepo=hodei-proxy install hello-hodei' \
                         ({} in {})",
                        rpm.dnf_version, FEDORA_IMAGE
                    ))
                    .origin(&format!("http://127.0.0.1:{port}/yum/{DNF_LAB}/"))
                    .sha256(&lab.package_sha)
            };
            if !output.status.success() {
                return evidence(
                    LabCase::new(CASE_DNF_TAMPER, TITLE_DNF_TAMPER).failed(format!(
                        "the container did not finish the refusal script:\n{stdout}\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    )),
                );
            }
            if !stdout.contains("TAMPERED_INSTALL_REFUSED") {
                return evidence(
                    LabCase::new(CASE_DNF_TAMPER, TITLE_DNF_TAMPER)
                        .failed(format!("the client did not fail closed: {}", stdout.trim())),
                );
            }
            // The refusal is at the content: the proxy fetched what the
            // upstream answered, measured it against the committed primary
            // and refused it. Nothing reached the client to install.
            if lab.upstream.hits(&rpm.path) == 0 {
                return evidence(
                    LabCase::new(CASE_DNF_TAMPER, TITLE_DNF_TAMPER).failed(
                        "the tampered bytes were never fetched, so no refusal was measured",
                    ),
                );
            }
            evidence(
                LabCase::new(CASE_DNF_TAMPER, TITLE_DNF_TAMPER)
                    .refused("the tampered package was refused and the client installed nothing"),
            )
        },
    );

    support::stop(&mut service);
}

/// REV-05 (HSP-390): the **individual package signature** is not a Hodei
/// guarantee — the proxy neither signs nor verifies packages — and when a
/// deployment policy demands it, the enforcement belongs to the **real
/// client**. These negative cases hold that line with the real `dnf5`:
///
/// - an **unsigned** package (the state of the fixture packages) under
///   `gpgcheck=1` is not installed;
/// - a package **signed by an unauthorized key** under `gpgcheck=1` is not
///   installed either, although its bytes are whole and its checksum is
///   exactly the one the signed metadata declares — the checksum guarantee
///   passes and only the signature check refuses.
///
/// In both passes the metadata check runs first (`makecache` under
/// `repo_gpgcheck=1` against the key the proxy serves) and has to pass: the
/// refusal is measured **at the package**, on content the proxy served
/// faithfully, never on a broken download.
#[test]
fn untrusted_package_signatures_fail_closed_for_a_real_dnf_client() {
    let Some(rpm) = the_real_rpm() else {
        return;
    };

    // The unsigned package: the metadata declares it and the upstream
    // serves it; the only thing between it and an install is the client's
    // gpg check.
    let unsigned_lab = the_dnf_lab(rpm, &rpm.bytes);
    let mut unsigned_service = start_dnf(&unsigned_lab, &[]);
    let unsigned_port = unsigned_service.port;

    a_case(
        CASE_DNF_UNSIGNED,
        TITLE_DNF_UNSIGNED,
        Scope::Product,
        Expectation::Refused,
        || {
            let script =
                dnf_refusal_script(&dnf_repo_file_checking_packages(unsigned_port), "UNSIGNED");
            let output =
                dnf_container_run(tempfile::tempdir().expect("a scratch dir").path(), &script);
            let evidence = |result: LabCase| {
                result
                    .command(&format!(
                        "bash -c 'dnf -y --disablerepo=* --enablerepo=hodei-proxy makecache; \
                         dnf -y --disablerepo=* --enablerepo=hodei-proxy install hello-hodei' \
                         (gpgcheck=1, {} in {})",
                        rpm.dnf_version, FEDORA_IMAGE
                    ))
                    .origin(&format!("http://127.0.0.1:{unsigned_port}/yum/{DNF_LAB}/"))
                    .sha256(&unsigned_lab.package_sha)
            };
            if let Err(cause) = dnf_refusal_holds(&output, "UNSIGNED") {
                return evidence(LabCase::new(CASE_DNF_UNSIGNED, TITLE_DNF_UNSIGNED).failed(cause));
            }
            if unsigned_lab.upstream.hits(&rpm.path) == 0 {
                return evidence(
                    LabCase::new(CASE_DNF_UNSIGNED, TITLE_DNF_UNSIGNED).failed(
                        "the unsigned package was never fetched, so no refusal was measured",
                    ),
                );
            }
            evidence(LabCase::new(CASE_DNF_UNSIGNED, TITLE_DNF_UNSIGNED).refused(
                "the unsigned package was refused by the real client and nothing was installed",
            ))
        },
    );

    support::stop(&mut unsigned_service);

    // The unauthorized-signed package: the bytes carry a signature made by
    // a key the client never imports. The metadata and its checksum declare
    // exactly these bytes, so every other guarantee passes and only the
    // signature check stands between the package and the install.
    let Some(signed) = the_signed_real_rpm(rpm) else {
        return;
    };
    let signed_lab = the_dnf_lab(signed, &signed.bytes);
    let mut signed_service = start_dnf(&signed_lab, &[]);
    let signed_port = signed_service.port;

    a_case(
        CASE_DNF_UNAUTHORIZED,
        TITLE_DNF_UNAUTHORIZED,
        Scope::Product,
        Expectation::Refused,
        || {
            let script = dnf_refusal_script(
                &dnf_repo_file_checking_packages(signed_port),
                "UNAUTHORIZED",
            );
            let output =
                dnf_container_run(tempfile::tempdir().expect("a scratch dir").path(), &script);
            let evidence = |result: LabCase| {
                result
                    .command(&format!(
                        "bash -c 'dnf -y --disablerepo=* --enablerepo=hodei-proxy makecache; \
                         dnf -y --disablerepo=* --enablerepo=hodei-proxy install hello-hodei' \
                         (gpgcheck=1, {} in {})",
                        signed.dnf_version, FEDORA_IMAGE
                    ))
                    .origin(&format!("http://127.0.0.1:{signed_port}/yum/{DNF_LAB}/"))
                    .sha256(&signed_lab.package_sha)
            };
            if let Err(cause) = dnf_refusal_holds(&output, "UNAUTHORIZED") {
                return evidence(
                    LabCase::new(CASE_DNF_UNAUTHORIZED, TITLE_DNF_UNAUTHORIZED).failed(cause),
                );
            }
            if signed_lab.upstream.hits(&signed.path) == 0 {
                return evidence(
                    LabCase::new(CASE_DNF_UNAUTHORIZED, TITLE_DNF_UNAUTHORIZED).failed(
                        "the unauthorized-signed package was never fetched, so no refusal was measured",
                    ),
                );
            }
            evidence(
                LabCase::new(CASE_DNF_UNAUTHORIZED, TITLE_DNF_UNAUTHORIZED).refused(
                    "the unauthorized-signed package was refused by the real client and nothing was installed",
                ),
            )
        },
    );

    support::stop(&mut signed_service);
}
