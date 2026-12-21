//! The matrix of capabilities is executable, and a client of it fails
//! when the declaration is fraudulent.
//!
//! The registry is the single origin of what a format and a modality
//! mean in this release: [`RepositoryFormat::serves_modes`] says what is
//! served, the capabilities endpoint says it out loud for the console,
//! the creation of a repository refuses what the registry refuses, and
//! the conformance profile (`hodei_catalog::conformance`) names the
//! suites that accredit every served cell.
//!
//! What is measured here is that the three voices stay one voice:
//!
//! - what the capabilities endpoint offers is exactly what the registry
//!   serves, cell by cell, with nothing offered that cannot be served
//!   and nothing served that is not offered;
//! - a configuration that the registry does not support is refused in
//!   the creation with a dialect error that names the format and the
//!   modality, for every declared combination;
//! - the suites the conformance profile selects exist in the workspace
//!   and speak of the format — and of the modality, when the modality is
//!   a composed one — they accredit;
//! - the evidence of every served cell is not a list of file names but
//!   **concrete cases**: the exact `#[test]` function, the client that
//!   function drives, and the modality it exercises, each one held by the
//!   real suite on disk — a mention in prose, a file name, or a comment
//!   is not a case;
//! - a case of one modality never accredits another cell, and one case
//!   accredits exactly one cell: a group case cannot stand for the proxy
//!   cell, however many proxy words its file carries;
//! - a fraudulent declaration fails the client: cargo accredited by the
//!   generic proxy suite, a modality promised without evidence, a suite
//!   erased, evidence that does not speak of what it accredits;
//! - the **declared** evidence (the cases the registry names) and the
//!   **observed** results (a run's PASS/FAIL/NOT_RUN, stamped with the
//!   build it ran on) are two different voices: a result of another
//!   build, a not-run and a failure verify nothing, and a deployment that
//!   says nothing about execution carries no verification at all.
//!
//! The selection is written to `target/uat/hsp142-capability-matrix.md`,
//! stamped with the version of the profile and the commit of the product
//! that ran it: which build accredits each cell is read, not remembered.
//! The report does not say the suites were executed here — the stages of
//! the pipeline execute them; it says they were selected and that the
//! declaration that selects them is coherent with the code on disk.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::handlers::capabilities::ConformanceEvidence;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::conformance::{
    Accreditation, AuditFailure, CaseCounts, CaseObservation, ConformanceCase, ConformanceCell,
    CountFailure, Outcome, PROFILE_VERSION, Verification, accredits, audit, count_cases,
    envelope_mismatch, parse_observation_report, refuses, route_prefix_of, served_pairs,
    verify_case, verify_cell, verify_observation,
};
use hodei_catalog::{RepositoryFormat, RepositoryMode};
use serde_json::{Value, json};
use tower::ServiceExt;

// The graph profile of the harness: a REAL Dgraph namespace per application.
#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::Workdir;

/// The account of the person who creates repositories in this test.
const ACCOUNT: &str = "acme";

/// The credential verifier of the test.
///
/// The token is the name of the person: there is no secret here, and the
/// account comes from the token and not from a header.
struct TestAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        let (account, name) = match token {
            "alice" => (ACCOUNT, "alice"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The policy of the test: alice may create and read repositories.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"CreateRepository",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// The application with a real catalog behind it.
///
/// The deployment is fully wired, the signing ring included: the matrix
/// equality this suite measures ("the wire offers exactly what the registry
/// serves") is a statement about a deployment whose dependencies exist, not
/// about a degraded one (an unconfigured `[signing]` legitimately drops the
/// terraform mirror from the offer, as the console contract measures).
async fn app_with(authorizer: Arc<dyn AuthorizerPort>) -> (axum::Router, Workdir) {
    app_with_evidence(authorizer, None).await
}

/// The application with the policy that creates repositories, carrying what
/// this deployment knows about observed conformance.
///
/// The evidence travels through the very builder a deployment uses: what
/// the wire then says about verification is what the deployment declared,
/// and nothing else.
async fn app_with_evidence(
    authorizer: Arc<dyn AuthorizerPort>,
    evidence: Option<ConformanceEvidence>,
) -> (axum::Router, Workdir) {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    tmp.apply(&mut config);
    let secret = tmp.path().join("signing-secret");
    std::fs::write(&secret, "hsp-142 matrix signing secret 0123456789abcdef")
        .expect("the signing secret is written");
    config.signing.keys = vec![hodei_artifacts_api::config::SigningKeyConfig {
        id: "matrix-k1".to_string(),
        secret_file: Some(secret.to_string_lossy().into_owned()),
        secret_env: None,
    }];

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap");
    let state = state
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(store.clone(), store.clone())
        .with_catalog_search(store.clone())
        .with_trust_ledger(Arc::new(tmp.tenant().trust_store().await));
    let state = match evidence {
        Some(evidence) => state.with_conformance_evidence(evidence),
        None => state,
    };

    (build_router(state, &config), tmp)
}

/// The application with the policy that creates repositories.
async fn app() -> (axum::Router, Workdir) {
    app_with(cedar()).await
}

/// A request with a credential.
fn request(method: &str, path: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

/// The body of an answer, read as JSON.
async fn the_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).expect("json")
}

/// The integration test targets of every member of the workspace, by
/// file stem, with the path of the file.
///
/// The members are read from the workspace manifest, not assumed: a
/// crate that joins the workspace brings its own test targets, and the
/// conformance profile names suites that may live in any of them.
fn test_targets() -> BTreeMap<String, PathBuf> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for member in workspace_members() {
        let Ok(entries) = fs::read_dir(member.join("tests")) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "rs")
                && let Some(name) = path.file_stem()
            {
                found.insert(name.to_string_lossy().into_owned(), path);
            }
        }
    }
    found
}

/// The directories of the members of the workspace.
fn workspace_members() -> Vec<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_else(|error| panic!("cannot read the workspace manifest: {error}"));

    let mut members = vec![root.clone()];
    let mut inside = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with("members") {
            inside = true;
            continue;
        }
        if inside {
            if line.starts_with(']') {
                break;
            }
            let member = line.trim().trim_end_matches(',').trim();
            let member = member.trim_matches('"');
            if !member.is_empty() && !member.starts_with('#') {
                members.push(root.join(member));
            }
        }
    }
    members
}

/// The commit of the product that runs this test.
///
/// The evidence of the matrix names the build that produced it: a cell
/// accredited without a version is a cell nobody can audit later. The
/// commit is read from git, best effort —a tree without git still runs,
/// and the report says so instead of lying.
fn the_commit() -> String {
    let answer = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    match answer {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => "unknown (no git in the tree that ran this test)".to_string(),
    }
}

/// The path of the report of the selection.
fn the_report_path() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("uat")
        .join("hsp142-capability-matrix.md")
}

/// The path of the declared-cases manifest of the selection.
///
/// The OCI packager attributes every receipt it merges against this
/// manifest — the same registry, rendered once by the test that holds
/// it against the disk — instead of trusting whatever suite and case
/// names a receipt claims (HSP-593 AC3). A tree whose selection never
/// ran carries no manifest, and the packager then attributes nothing:
/// absence is not verification there either.
fn the_declared_cases_path() -> PathBuf {
    the_report_path().with_file_name("hsp142-declared-cases.json")
}

/// The declared-cases manifest: one entry per declared case, with the
/// format and modality that own it, whether it drives a native client,
/// and the route prefix its receipts must live under.
fn the_declared_cases(cells: &[ConformanceCell]) -> String {
    let entries: Vec<Value> = cells
        .iter()
        .flat_map(|cell| {
            cell.cases.iter().map(move |case| {
                json!({
                    "suite": case.suite,
                    "case": case.case,
                    "client": case.client,
                    "modality": case.modality,
                    "format": cell.format.as_str(),
                    "native": case.is_native_for(cell.format),
                    "route_prefix": route_prefix_of(cell.format),
                })
            })
        })
        .collect();
    serde_json::to_string_pretty(&Value::Array(entries)).expect("the manifest serializes")
}

/// The report of the selection, in the language of the product.
fn the_report(cells: &[ConformanceCell], commit: &str) -> String {
    let mut report = String::new();
    report.push_str("# Matriz de capacidades ejecutable — informe de selección\n\n");
    let counts = count_cases(cells).expect("the report counts without a duplicated case");
    report.push_str(&format!(
        "- Perfil del registro: `{PROFILE_VERSION}`\n- Commit del producto que ejecutó la selección: `{commit}`\n- Casos declarados por caso: {} totales, {} nativos, {} de protocolo (el conteo es por caso, nunca por celda: una celda mixta no infla el total nativo)\n\n",
        counts.total, counts.native, counts.protocol
    ));
    report.push_str(
        "**Lo que este informe certifica y lo que no.** Certifica que la \
         declaración del registro es coherente consigo misma: cada celda \
         servida tiene suites que la acreditan, cada celda rechazada lo \
         está también en la configuración, y cada suite seleccionada \
         existe en el workspace y nombra al formato —y a la modalidad \
         compuesta— que acredita. **No** ejecuta aquí las suites de \
         conformance por formato (eso lo hacen los stages de la \
         pipeline), ni certifica clientes reales, versiones o red: la \
         ejecución de cada suite es su propia evidencia.\n\n",
    );
    report.push_str(
        "| Formato | Modalidad | Dialecto | Declarable | Servida | Acreditación | Suites cliente nativo | Suites totales | Suites que prueban el rechazo | Nota |\n",
    );
    report.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for cell in cells {
        report.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            cell.format.as_str(),
            cell.mode.as_str(),
            cell.dialect,
            if cell.declarable { "sí" } else { "no" },
            if cell.served { "sí" } else { "no" },
            cell.status.as_str(),
            if cell.native_client_evidence().is_empty() {
                "—".to_string()
            } else {
                cell.native_client_evidence().join(", ")
            },
            if cell.evidence.is_empty() {
                "—".to_string()
            } else {
                cell.evidence.join(", ")
            },
            if cell.refusal_evidence.is_empty() {
                "—".to_string()
            } else {
                cell.refusal_evidence.join(", ")
            },
            if cell.note.is_empty() {
                "—"
            } else {
                cell.note
            },
        ));
    }
    report.push_str("\n## Casos concretos declarados (la evidencia declarada)\n\n");
    report.push_str(
        "Cada celda servida declara casos concretos: la función de test exacta, el cliente          que esa función maneja y la modalidad que ejercita. Esto es la evidencia          **declarada** del registro; el resultado **observado** de cada caso (PASS, FAIL,          NOT_RUN, con SHA, versión de cliente y recorrido) vive en el informe de ejecución          que la pipeline produce, y nunca en esta tabla: una declaración no es una \
         ejecución, y un nombre de fichero no acredita nada.\n\n",
    );
    report.push_str(
        "| Formato | Modalidad | Suite | Caso (función de test) | Cliente | Modalidad del caso |\n",
    );
    report.push_str("|---|---|---|---|---|---|\n");
    for cell in cells {
        for case in cell.cases {
            report.push_str(&format!(
                "| {} | {} | `{}` | `{}` | `{}` | {} |\n",
                cell.format.as_str(),
                cell.mode.as_str(),
                case.suite,
                case.case,
                case.client,
                case.modality,
            ));
        }
    }
    report
}

/// What the capabilities endpoint offers, by format name.
async fn the_offered(app: &axum::Router) -> BTreeMap<String, Vec<String>> {
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    let mut offered = BTreeMap::new();
    for format in body["formats"].as_array().expect("the formats") {
        let name = format["name"].as_str().expect("the name").to_string();
        let modes = format["modes"]
            .as_array()
            .expect("the modes")
            .iter()
            .map(|mode| mode.as_str().expect("the mode").to_string())
            .collect();
        offered.insert(name, modes);
    }
    offered
}

/// What the release serves, by format name: the registry itself.
fn the_servable() -> BTreeMap<String, Vec<String>> {
    let mut servable = BTreeMap::new();
    for (format, mode) in served_pairs() {
        servable
            .entry(format.as_str().to_string())
            .or_insert_with(Vec::new)
            .push(mode.as_str().to_string());
    }
    servable
}

/// What the capabilities endpoint offers is exactly what the registry
/// serves: nothing offered that cannot be served, nothing served that is
/// not offered, no format declared but unserved on the wire, and every cell
/// in `declared_formats` distinguishes declarable, served, dialect, and
/// native-client accreditation coherently with the common catalog registry.
#[tokio::test]
async fn the_capabilities_offer_exactly_what_the_release_serves() {
    let (app, _tmp) = app().await;
    assert_eq!(
        the_offered(&app).await,
        the_servable(),
        "the wire and the registry are one voice"
    );
    for format in RepositoryFormat::declared() {
        if !RepositoryFormat::served().contains(format) {
            assert!(
                !the_servable().contains_key(format.as_str()),
                "a format the release does not serve is not servable: {}",
                format.as_str()
            );
        }
    }

    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    let declared = body["declared_formats"]
        .as_array()
        .expect("declared_formats array");
    assert_eq!(declared.len(), RepositoryFormat::declared().len());
    assert_eq!(body["deployment"]["rpm_snapshots"]["available"], true);
    assert_eq!(body["deployment"]["signed_urls"]["available"], true);
    // The mirror of the upstream MCP registry is a capability that a
    // deployment **declares**: this deployment declares no upstream to
    // mirror, so it does not mirror, and it says why instead of saying
    // nothing.
    assert_eq!(body["deployment"]["mcp_mirror"]["available"], false);
    assert_eq!(
        body["deployment"]["mcp_mirror"]["reason"],
        "the MCP registry mirror is not configured in this deployment"
    );
    let rpm_declared = declared
        .iter()
        .find(|entry| entry["name"] == "rpm")
        .expect("rpm declared");
    let rpm_proxy_declared = rpm_declared["operations"]
        .as_array()
        .expect("rpm declared operations")
        .iter()
        .find(|entry| entry["mode"] == "proxy")
        .expect("rpm proxy declared operation");
    assert_eq!(
        rpm_proxy_declared["requires"],
        json!(["proxy", "rpm_snapshots"])
    );

    for cell in hodei_catalog::conformance_matrix() {
        let format_entry = declared
            .iter()
            .find(|entry| entry["name"] == cell.format.as_str())
            .unwrap_or_else(|| panic!("declared_formats missing format {}", cell.format.as_str()));
        let op = format_entry["operations"]
            .as_array()
            .expect("operations array")
            .iter()
            .find(|entry| entry["mode"] == cell.mode.as_str())
            .unwrap_or_else(|| {
                panic!(
                    "declared_formats missing operation {}/{}",
                    cell.format.as_str(),
                    cell.mode.as_str()
                )
            });
        assert_eq!(op["dialect"], cell.dialect);
        assert_eq!(op["declarable"], cell.declarable);
        assert_eq!(op["served"], cell.served);
        assert_eq!(op["accreditation"], cell.status.wire_str());
        assert_eq!(
            op["accredited_with_native_client"],
            cell.status.is_native_client_accredited()
        );
    }

    // HSP-593 AC2: PyPI, NuGet, Go, RPM and npm against their direct
    // proxies —and APT against proxy and group— are accredited with
    // the real native client by cases that already existed in their
    // suites and that `verify_case` holds against the disk in the
    // selection test below. Each cell is mixed: the native case
    // accredits the cell, and the protocol case declared beside it
    // stays protocol, counted per case and never relabeled.
    for (format, mode, suite) in [
        (
            RepositoryFormat::PyPi,
            RepositoryMode::Proxy,
            "hsp112_pypi_e2e",
        ),
        (
            RepositoryFormat::NuGet,
            RepositoryMode::Proxy,
            "hsp120_nuget_e2e",
        ),
        (
            RepositoryFormat::Go,
            RepositoryMode::Proxy,
            "hsp121_go_client",
        ),
        (
            RepositoryFormat::Rpm,
            RepositoryMode::Proxy,
            "hsp235_rpm_proxy",
        ),
        (
            RepositoryFormat::Apt,
            RepositoryMode::Proxy,
            "hsp195_apt_dgraph_it",
        ),
        (
            RepositoryFormat::Apt,
            RepositoryMode::Group,
            "hsp195_apt_dgraph_it",
        ),
        (
            RepositoryFormat::Npm,
            RepositoryMode::Proxy,
            "hsp111_npm_cli",
        ),
    ] {
        let cell = hodei_catalog::conformance_cell(format, mode);
        assert_eq!(
            cell.status,
            Accreditation::NativeClient,
            "{}/{} is accredited with its standalone native client (HSP-593 AC2)",
            format.as_str(),
            mode.as_str()
        );
        assert!(cell.status.is_native_client_accredited());
        assert!(
            cell.native_client_evidence().contains(&suite),
            "{}/{} is proven by the native suite `{suite}`",
            format.as_str(),
            mode.as_str()
        );
        assert_eq!(
            cell.native_case_count(),
            1,
            "{}/{} declares exactly one native case beside its protocol case",
            format.as_str(),
            mode.as_str()
        );
        assert_eq!(cell.protocol_case_count(), 1);
    }

    // Maven Proxy was reconciled in the same pass and stays
    // protocol-only: the real `mvn` resolves through the group, and
    // no standalone mvn-against-proxy case exists on disk, so a group
    // receipt must never accredit the proxy cell. Protocol-only cells
    // must never be offered as native-client accredited.
    let maven_proxy =
        hodei_catalog::conformance_cell(RepositoryFormat::Maven2, RepositoryMode::Proxy);
    assert_eq!(
        maven_proxy.status,
        Accreditation::ProtocolOnly,
        "maven2/proxy must stay protocol_only until a standalone mvn-against-proxy case exists"
    );
    assert!(!maven_proxy.status.is_native_client_accredited());
    assert_eq!(maven_proxy.native_case_count(), 0);

    // A deployment that says nothing about execution carries no
    // verification block at all: absence is not verification, and silence
    // is not a lie. The declared accreditation of the registry is what
    // the wire says, and nothing more.
    for format in declared.iter() {
        for operation in format["operations"].as_array().expect("operations") {
            assert!(
                operation.get("conformance").is_none(),
                "{}:{} carries a verification block although the deployment says nothing about execution",
                format["name"].as_str().expect("the name"),
                operation["mode"].as_str().expect("the mode")
            );
        }
    }
}

/// A configuration the registry does not support is refused in the
/// creation with a dialect error that names the format and the
/// modality, for every declared combination — with the helm
/// formats that are declared and not served among them.
#[tokio::test]
async fn every_unsupported_config_is_refused_with_a_dialect_error() {
    let (app, _tmp) = app().await;

    let mut refused = Vec::new();
    for &format in RepositoryFormat::declared() {
        for mode in [
            RepositoryMode::Hosted,
            RepositoryMode::Proxy,
            RepositoryMode::Group,
        ] {
            if format.supports(&mode) {
                continue;
            }
            let name = format!("reject-{}-{}", format.as_str(), mode.as_str());
            let response = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/catalog/repositories",
                    "alice",
                    Some(json!({
                        "name": name,
                        "format": format.as_str(),
                        "mode": mode.as_str(),
                    })),
                ))
                .await
                .expect("the response");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "the configuration {}/{name} is refused",
                format.as_str()
            );
            let body = the_body(response).await;
            let message = body["message"].as_str().unwrap_or_default().to_string();
            assert_eq!(
                body["error"], "invalid",
                "the refusal is a dialect error: {message}"
            );
            assert!(
                message.contains(format.as_str()) && message.contains(mode.as_str()),
                "the refusal names the format and the modality: {message}"
            );
            refused.push((format, mode));
        }
    }

    // The refusals cover every declared combination the release does not
    // serve, and not one more: the loop is the walk of the matrix, not a
    // sample of it.
    let expected: Vec<(RepositoryFormat, RepositoryMode)> = {
        let modes = [
            RepositoryMode::Hosted,
            RepositoryMode::Proxy,
            RepositoryMode::Group,
        ];
        let mut pairs: Vec<_> = RepositoryFormat::declared()
            .iter()
            .flat_map(|format| modes.iter().map(move |mode| (*format, *mode)))
            .filter(|(format, mode)| !format.supports(mode))
            .collect();
        pairs.sort_by_key(|(format, mode)| (format.as_str(), mode.as_str()));
        pairs
    };
    let mut actual = refused;
    actual.sort_by_key(|(format, mode)| (format.as_str(), mode.as_str()));
    assert_eq!(actual, expected, "every declared combination is walked");

    // Cargo group is served and accredited with the real client since the
    // composed sparse index was proven (HSP-363), and the registry says so
    // with its own note.
    let cargo_group =
        hodei_catalog::conformance_cell(RepositoryFormat::Cargo, RepositoryMode::Group);
    assert_eq!(
        cargo_group.status,
        Accreditation::NativeClient,
        "the cargo group is accredited with the real client (hsp363_cargo_group_cli)"
    );
    assert!(
        !cargo_group.note.is_empty(),
        "the cargo group cell carries its composition semantics"
    );

    // And one combination that the registry serves is accepted: the loop
    // is not a walk that refuses everything.
    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({ "name": "accepted", "format": "raw", "mode": "hosted" })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::CREATED);
}

/// The conformance profile selects the suites that accredit every cell,
/// and every suite it selects exists in the workspace and speaks of the
/// format — and of the composed modality — it accredits. The selection
/// is written to `target/uat/`, stamped with the version of the profile
/// and the commit of the product.
#[test]
fn the_matrix_selects_the_suites_that_accredit_each_cell() {
    let matrix = hodei_catalog::conformance_matrix();
    audit(&matrix, RepositoryFormat::declared(), &served_pairs())
        .expect("the registry is coherent: every served cell is accredited and every accreditation is served");

    let targets = test_targets();
    let mut selected = 0;
    let mut verified_cases = 0;
    let mut failures = Vec::new();
    for cell in &matrix {
        for stem in cell.suites() {
            selected += 1;
            let Some(path) = targets.get(stem) else {
                failures.push(format!(
                    "the cell {}/{} selects `{stem}`, which is no test target of this workspace",
                    cell.format.as_str(),
                    cell.mode.as_str()
                ));
                continue;
            };
            let content =
                fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
            let answer = match cell.status {
                Accreditation::NativeClient | Accreditation::ProtocolOnly => {
                    accredits(cell, stem, &content).map_err(|failure| failure.detail)
                }
                Accreditation::NotSupported => {
                    refuses(cell, stem, &content).map_err(|failure| failure.detail)
                }
            };
            if let Err(detail) = answer {
                failures.push(format!(
                    "the cell {}/{} names `{stem}` and the suite does not speak of it: {detail}",
                    cell.format.as_str(),
                    cell.mode.as_str()
                ));
            }
        }
        // The declared evidence is not a list of file names: every served
        // cell declares concrete cases, and each one must be a real
        // `#[test]` function on disk whose body drives the declared client
        // and speaks of the modality the cell names. This is what
        // separates a case from a mention in prose, a file name, or a
        // comment.
        for case in cell.cases {
            let Some(path) = targets.get(case.suite) else {
                failures.push(format!(
                    "the cell {}/{} declares `{}`, whose suite is no test target of this workspace",
                    cell.format.as_str(),
                    cell.mode.as_str(),
                    case.reference()
                ));
                continue;
            };
            let content =
                fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
            if let Err(mismatch) = verify_case(cell, case, &content) {
                failures.push(format!(
                    "the cell {}/{} declares `{}` and the suite does not hold it as declared: {}",
                    cell.format.as_str(),
                    cell.mode.as_str(),
                    case.reference(),
                    mismatch.detail
                ));
            } else if case.is_native_for(cell.format) {
                // Per case, never per cell (HSP-593): a native-client
                // cell that also declares protocol cases counts only
                // its native ones here. Counting the whole cell
                // inflated the native total from 49 to 69 at intake.
                verified_cases += 1;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "the declaration of the registry does not hold against the code on disk:\n  - {}",
        failures.join("\n  - ")
    );
    assert!(
        selected >= 30,
        "the profile names {selected} suites; the matrix that was accredited named more, \
         and an evidence table that shrinks is an evidence table that was gutted"
    );
    assert!(
        verified_cases >= 30,
        "the profile holds {verified_cases} native client cases; the matrix that was \
         accredited held more, and a case table that shrinks is a case table that was gutted"
    );
    // HSP-593 AC1: the count that distinguishes the collection is per
    // case. At intake it held 49 native and 28 protocol cases; AC2
    // declared seven more native cases that already existed on disk,
    // so the pinned detail is 56 native and 28 protocol — and every
    // native case declared is one this loop verified against its
    // suite on disk, neither more nor fewer.
    let counts = count_cases(&matrix).expect("the registry counts without a duplicated case");
    assert_eq!(
        counts,
        CaseCounts {
            total: 84,
            native: 56,
            protocol: 28,
        },
        "the collection distinguishes its native cases from its protocol cases per case"
    );
    assert_eq!(
        verified_cases, counts.native,
        "the native cases verified on disk are exactly the native cases declared"
    );

    let nuget_group =
        hodei_catalog::conformance_cell(RepositoryFormat::NuGet, RepositoryMode::Group);
    assert_eq!(
        nuget_group.evidence,
        &["hsp231_nuget_group"],
        "nuget group is accredited by its group conformance suite"
    );

    // The galaxy cells speak the collections API v3, and only that one:
    // the legacy roles API is not a dialect this release serves. The
    // proxy is accredited with the real client, because the real client
    // is the one that proves that the signed redirections of the
    // upstream are resolved here and never handed to it.
    for mode in [RepositoryMode::Hosted, RepositoryMode::Proxy] {
        let galaxy = hodei_catalog::conformance_cell(RepositoryFormat::Galaxy, mode);
        assert_eq!(
            galaxy.dialect,
            "ansible-galaxy-v3",
            "the galaxy cell speaks the collections API v3: {}",
            mode.as_str()
        );
        assert_eq!(
            galaxy.status,
            Accreditation::NativeClient,
            "the galaxy cell is accredited with the real client: {}",
            mode.as_str()
        );
        assert_eq!(
            galaxy.native_client_evidence(),
            vec!["hsp217_galaxy_client"],
            "the galaxy cell is proven by a real client binary: {}",
            mode.as_str()
        );
    }
    // The hosted cell is proven by the client suite; the proxy cell is
    // proven by it too and by the protocol suite that proves the
    // refusals of the signed redirection.
    assert_eq!(
        hodei_catalog::conformance_cell(RepositoryFormat::Galaxy, RepositoryMode::Hosted).evidence,
        &["hsp217_galaxy_client"],
        "the galaxy hosted cell is proven by the galaxy client suite"
    );
    assert_eq!(
        hodei_catalog::conformance_cell(RepositoryFormat::Galaxy, RepositoryMode::Proxy).evidence,
        &["hsp217_galaxy_client", "hsp367_galaxy_proxy"],
        "the galaxy proxy cell is proven by the client suite and by the protocol suite"
    );
    let galaxy_group =
        hodei_catalog::conformance_cell(RepositoryFormat::Galaxy, RepositoryMode::Group);
    assert_eq!(
        galaxy_group.dialect, "ansible-galaxy-v3",
        "the galaxy group speaks the collections API v3 too"
    );
    assert_eq!(
        galaxy_group.status,
        Accreditation::NativeClient,
        "the galaxy group is accredited with the real client"
    );
    assert_eq!(
        galaxy_group.evidence,
        &["hsp376_galaxy_group"],
        "the galaxy group cell is proven by the galaxy group suite"
    );
    assert_eq!(
        galaxy_group.native_client_evidence(),
        vec!["hsp376_galaxy_group"],
        "the galaxy group cell is proven by a real client binary"
    );
    // The proxy of models is accredited by the suite that exercises it
    // with the real client (HSP-368), and the hosted modality is
    // accredited by the suite that publishes a model with the real
    // client and downloads it by its commit (HSP-369).
    let hf_proxy = hodei_catalog::conformance_cell(RepositoryFormat::Hf, RepositoryMode::Proxy);
    assert_eq!(hf_proxy.dialect, "hf-hub-proxy");
    assert_eq!(hf_proxy.evidence, &["hsp368_hf_proxy"]);
    assert_eq!(hf_proxy.native_client_evidence(), vec!["hsp368_hf_proxy"]);
    assert_eq!(hf_proxy.status, Accreditation::NativeClient);
    let hf_hosted = hodei_catalog::conformance_cell(RepositoryFormat::Hf, RepositoryMode::Hosted);
    assert_eq!(hf_hosted.dialect, "hf-hub-hosted");
    assert_eq!(hf_hosted.evidence, &["hsp369_hf_hosted_client"]);
    assert_eq!(
        hf_hosted.native_client_evidence(),
        vec!["hsp369_hf_hosted_client"]
    );
    assert_eq!(hf_hosted.status, Accreditation::NativeClient);
    assert!(hf_hosted.declarable && hf_hosted.served);
    let hf_group = hodei_catalog::conformance_cell(RepositoryFormat::Hf, RepositoryMode::Group);
    assert_eq!(hf_group.status, Accreditation::NotSupported);
    assert!(!hf_group.declarable && !hf_group.served);

    let commit = the_commit();
    let report = the_report(&matrix, &commit);
    let path = the_report_path();
    fs::create_dir_all(path.parent().expect("the report has a directory")).expect("the directory");
    fs::write(&path, report).expect("the report is written");
    // The machine-readable twin of the same declaration: the OCI
    // packager attributes receipts against it (HSP-593 AC3).
    let declared_path = the_declared_cases_path();
    fs::write(&declared_path, the_declared_cases(&matrix))
        .expect("the declared-cases manifest is written");
}

/// HSP-593 AC1: a duplicated case is detected —by the audit and by
/// the per-case count— and never counted twice, and a mixed cell
/// counts each of its cases by its own client.
#[test]
fn a_duplicated_case_is_detected_and_a_mixed_cell_counts_per_case() {
    fn leaked(mut cases: Vec<ConformanceCase>) -> &'static [ConformanceCase] {
        cases.shrink_to_fit();
        Box::leak(cases.into_boxed_slice())
    }

    // A mixed cell built from the real galaxy group cell: its first
    // three cases are two ansible cases and one wire case, and the
    // count says exactly that — the cell's NativeClient status does
    // not relabel the wire case.
    let galaxy_group =
        hodei_catalog::conformance_cell(RepositoryFormat::Galaxy, RepositoryMode::Group);
    let mut mixed = galaxy_group;
    mixed.cases = leaked(galaxy_group.cases[..3].to_vec());
    assert_eq!(
        count_cases(&[mixed]).expect("two native, one protocol"),
        CaseCounts {
            total: 3,
            native: 2,
            protocol: 1,
        },
        "the mixed cell counts per case, never per cell"
    );

    // The same case declared twice inside one cell: the audit refuses
    // it as reused and the count refuses it as duplicated. Neither
    // path counts it twice.
    let mut doctored = hodei_catalog::conformance_matrix();
    for cell in doctored.iter_mut() {
        if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Hosted {
            let duplicate = cell.cases[0];
            let mut cases = cell.cases.to_vec();
            cases.push(duplicate);
            cell.cases = leaked(cases);
        }
    }
    let failure = audit(&doctored, RepositoryFormat::declared(), &served_pairs())
        .expect_err("the same case declared twice in one cell is a fraud");
    assert!(
        matches!(failure, AuditFailure::CaseReused { .. }),
        "the audit names the reuse: {failure}"
    );
    assert_eq!(
        count_cases(&doctored),
        Err(CountFailure::DuplicatedCase {
            reference: "hsp119_cargo_cli::cargo_publishes_adds_and_builds_against_the_registry"
                .to_string(),
        }),
        "the count refuses the duplicate instead of counting it twice"
    );

    // And across cells: one case, one cell, whichever modality the
    // second declaration pretends.
    let mut doctored = hodei_catalog::conformance_matrix();
    let donor = doctored
        .iter()
        .find(|cell| cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Hosted)
        .expect("the cargo hosted cell")
        .cases[0];
    for cell in doctored.iter_mut() {
        if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Proxy {
            let mut cases = cell.cases.to_vec();
            cases.push(donor);
            cell.cases = leaked(cases);
        }
    }
    assert!(
        matches!(
            count_cases(&doctored),
            Err(CountFailure::DuplicatedCase { .. })
        ),
        "a case reused across cells is detected at counting time too"
    );
}

/// A fraudulent declaration fails the client, and the client is told
/// why.
///
/// The four frauds are the ones the matrix has to survive: a cell
/// accredited outside the service, a modality promised without
/// evidence, an accreditation whose suite was erased, and —the one the
/// encargo names— cargo hosted accredited by the generic proxy suite,
/// whose text this test reads from the workspace to be sure the real
/// content fails the real rule.
#[test]
fn a_fraudulent_declaration_fails_the_client() {
    // A cell accredited for a modality the release does not serve: the
    // declaration says terraform group is accredited, and the release
    // does not serve terraform group at all.
    let mut matrix = hodei_catalog::conformance_matrix();
    for cell in matrix.iter_mut() {
        if cell.format == RepositoryFormat::Terraform && cell.mode == RepositoryMode::Group {
            cell.declarable = true;
            cell.served = true;
            cell.status = Accreditation::NativeClient;
            cell.evidence = &["hsp900_terraform_group"];
            cell.cases = &[];
            cell.note = "";
        }
    }
    let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
        .expect_err("terraform group is not served: the accreditation is a fraud");
    assert!(
        failure.to_string().contains("terraform") && failure.to_string().contains("group"),
        "the explanation names the cell: {failure}"
    );

    // A modality the declaration promises without evidence: the served
    // cell loses its proof in the doctored matrix, and the promise is
    // refused with the rule it broke.
    let mut doctored = hodei_catalog::conformance_matrix();
    for cell in doctored.iter_mut() {
        if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Group {
            cell.declarable = false;
            cell.served = false;
            cell.status = Accreditation::NotSupported;
            cell.evidence = &[];
            cell.cases = &[];
        }
    }
    let failure = audit(&doctored, RepositoryFormat::declared(), &served_pairs())
        .expect_err("no suite accredits the promise of cargo group");
    assert_eq!(
        failure,
        AuditFailure::ServedWithoutAccreditation {
            format: "cargo",
            mode: "group"
        },
        "the promise is refused with the rule it broke"
    );

    // An accreditation whose suite was erased.
    let mut matrix = hodei_catalog::conformance_matrix();
    for cell in matrix.iter_mut() {
        if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Hosted {
            cell.evidence = &[];
        }
    }
    let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
        .expect_err("cargo hosted is accredited without a single suite");
    assert!(
        failure.to_string().contains("cargo"),
        "the explanation names the cell whose proof was erased: {failure}"
    );

    // Cargo hosted accredited by the generic proxy suite: the shape is
    // right, the names are right, and the suite does not speak of
    // cargo. The content is the real content of the real suite.
    let targets = test_targets();
    let stem = "hsp106_proxy_e2e";
    let path = targets
        .get(stem)
        .unwrap_or_else(|| panic!("the suite {stem} exists in this workspace"));
    let content = fs::read_to_string(path).expect("the content of the suite");
    let fraudulent = ConformanceCell {
        evidence: &["hsp106_proxy_e2e"],
        ..hodei_catalog::conformance_cell(RepositoryFormat::Cargo, RepositoryMode::Hosted)
    };
    let mismatch = accredits(&fraudulent, stem, &content)
        .expect_err("the generic proxy suite does not speak of cargo");
    assert!(
        mismatch.detail.contains("cargo"),
        "the explanation names the format: {mismatch}"
    );

    // And the honest cell passes the same rule with the same content
    // rule applied where it belongs: the npm hosted case is a real test
    // function in the real suite, its body drives the real npm binary,
    // and the cell declares it as such.
    let npm_hosted = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Hosted);
    let case = npm_hosted
        .cases
        .iter()
        .find(|case| case.case == "npm_publishes_installs_tags_deprecates_and_cannot_unpublish")
        .expect("npm hosted declares its publish case");
    let path = targets
        .get(case.suite)
        .unwrap_or_else(|| panic!("the suite {} exists in this workspace", case.suite));
    let content = fs::read_to_string(path).expect("the content of the suite");
    accredits(&npm_hosted, case.suite, &content)
        .expect("the npm suite speaks of npm and of the modality it exercises");
    verify_case(&npm_hosted, case, &content)
        .expect("npm hosted is accredited by a real case with a real client");

    // Promoting a protocol case to a native client must fail against
    // the real file on disk: the rpm proxy cell declares a real dnf
    // case since HSP-593 (AC2), but its protocol case beside it drives
    // no native client process, so that body cannot carry a native
    // accreditation however the declaration is relabeled.
    let rpm_proxy = hodei_catalog::conformance_cell(RepositoryFormat::Rpm, RepositoryMode::Proxy);
    let case = rpm_proxy
        .cases
        .iter()
        .find(|case| !case.is_native_for(rpm_proxy.format))
        .expect("rpm proxy still declares its protocol case");
    let path = targets
        .get(case.suite)
        .unwrap_or_else(|| panic!("the suite {} exists in this workspace", case.suite));
    let content = fs::read_to_string(path).expect("the content of the suite");
    let promoted = ConformanceCase {
        client: "dnf",
        ..*case
    };
    let promoted_cell = ConformanceCell {
        cases: Box::leak(vec![promoted].into_boxed_slice()),
        ..rpm_proxy
    };
    let mismatch = verify_case(&promoted_cell, &promoted, &content)
        .expect_err("a protocol case cannot carry a native client accreditation");
    assert!(
        mismatch.detail.contains("client process") || mismatch.detail.contains("client `dnf`"),
        "the explanation states that no native client process is invoked: {mismatch}"
    );
}

/// The deployment that declares what it observed says it on the wire,
/// through the same builder a deployment uses at the boot: the build it
/// runs, and the results a run recorded. A cell whose cases all passed on
/// this build says `verified`; the others say `unverified` with the
/// reason; and the operational `served` of the deployment does not move
/// with any of it.
#[tokio::test]
async fn the_capabilities_of_a_deployment_with_evidence_say_what_it_observed() {
    let npm_group = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
    let case = npm_group.cases.first().expect("npm group declares a case");
    let report = serde_json::json!({
        "commit": "the-build-this-deployment-runs",
        "observations": [{
            "suite": case.suite,
            "case": case.case,
            "outcome": "pass",
            "commit": "the-build-this-deployment-runs",
            "client_version": "npm 10.8.1",
            "route": "/npm/npm-all/left-pad",
        }]
    });
    let evidence = ConformanceEvidence {
        report_unreadable: false,
        deployment_commit: Some("the-build-this-deployment-runs".to_string()),
        report: Some(parse_observation_report(&report.to_string()).expect("the report parses")),
    };
    let (app, _tmp) = app_with_evidence(cedar(), Some(evidence)).await;
    let body = the_body(
        app.clone()
            .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
            .await
            .expect("the response"),
    )
    .await;

    // Every **served** operation carries a verification block (a refused
    // cell declares no case, and verifies nothing about nothing), and the
    // group cell's observed case is named on the wire with its route and
    // client version.
    let mut saw_a_block = false;
    for format in body["declared_formats"].as_array().expect("declared") {
        for operation in format["operations"].as_array().expect("operations") {
            let block = &operation["conformance"];
            if operation["served"] != true {
                assert!(
                    block.is_null(),
                    "{}:{} is not served and carries a verification block",
                    format["name"].as_str().expect("the name"),
                    operation["mode"].as_str().expect("the mode")
                );
                continue;
            }
            assert!(
                block.is_object(),
                "{}:{} carries no verification block although the deployment declared its evidence",
                format["name"].as_str().expect("the name"),
                operation["mode"].as_str().expect("the mode")
            );
            assert!(
                block["status"] == "verified" || block["status"] == "unverified",
                "the verdict is one of the two words: {}",
                block["status"]
            );
            saw_a_block = true;
        }
    }
    assert!(saw_a_block, "the wire carries verification blocks");

    let npm = body["declared_formats"]
        .as_array()
        .expect("declared")
        .iter()
        .find(|format| format["name"] == "npm")
        .expect("npm is declared");
    let group = npm["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .find(|operation| operation["mode"] == "group")
        .expect("npm group is declared");
    let block = &group["conformance"];
    assert_eq!(block["verified"], true);
    assert_eq!(block["status"], "verified");
    assert_eq!(block["deployment_commit"], "the-build-this-deployment-runs");
    let case_block = block["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|entry| entry["case"] == case.case)
        .expect("the group case is on the wire");
    assert_eq!(case_block["status"], "verified");
    assert_eq!(case_block["client_version"], "npm 10.8.1");
    assert_eq!(case_block["route"], "/npm/npm-all/left-pad");

    // The proxy cell has its own cases, and the group case's pass is not
    // its proof: it says unverified, with the reason that names the case
    // that never lined up.
    let proxy = npm["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .find(|operation| operation["mode"] == "proxy")
        .expect("npm proxy is declared");
    let block = &proxy["conformance"];
    assert_eq!(block["verified"], false);
    assert_eq!(block["status"], "unverified");
    assert!(
        block["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("no execution result")),
        "the reason says what is missing: {block}"
    );

    // And the deployment still serves what it always served: the
    // verification of the evidence and the availability of the deployment
    // are two different facts.
    assert_eq!(group["served"], true);
    assert_eq!(proxy["served"], true);
}

/// The declared and the observed are two different voices, and a client
/// of the matrix is told which one it is hearing.
///
/// The registry declares cases; a run observes them. The observation
/// carries the SHA it ran on, the client version that ran it and the
/// route it exercised, and a report that did not run the case, or ran it
/// for another build, verifies nothing — the same rule the capabilities
/// endpoint applies, measured here on the pure types.
#[test]
fn the_declaration_and_the_observation_are_two_voices() {
    let npm_group = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
    let case = npm_group.cases.first().expect("npm group declares a case");

    // The report says what ran, where, with what, and on which build.
    let report = serde_json::json!({
        "commit": "b1",
        "observations": [{
            "suite": case.suite,
            "case": case.case,
            "outcome": "pass",
            "commit": "b1",
            "client_version": "npm 10.8.1",
            "route": "/npm/npm-all/left-pad",
        }]
    });
    let parsed = parse_observation_report(&report.to_string()).expect("the report parses");
    assert_eq!(parsed.commit, "b1");
    assert_eq!(parsed.observations.len(), 1);

    // A pass on this very build verifies, with the route and the client
    // version the run recorded.
    let verdict = verify_observation(case, &parsed.observations, "b1", RepositoryFormat::Npm);
    assert!(verdict.is_verified());
    let Verification::Verified {
        client_version,
        route,
        ..
    } = verdict
    else {
        panic!("a pass on this build verifies");
    };
    assert_eq!(client_version.as_deref(), Some("npm 10.8.1"));
    assert_eq!(route.as_deref(), Some("/npm/npm-all/left-pad"));

    // The same bytes on another build verify nothing, and say which build
    // they belong to. A NOT_RUN verifies nothing, and says so.
    let foreign = CaseObservation {
        suite: case.suite.to_string(),
        case: case.case.to_string(),
        outcome: Outcome::Pass,
        commit: "another-build".to_string(),
        client_version: None,
        route: None,
    };
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&foreign),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified()
            && verdict
                .reason()
                .is_some_and(|reason| reason.contains("another-build")),
        "a foreign build is not this deployment's verification: {verdict:?}"
    );
    let not_run = CaseObservation {
        outcome: Outcome::NotRun,
        commit: "b1".to_string(),
        ..foreign
    };
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&not_run),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified()
            && verdict
                .reason()
                .is_some_and(|reason| reason.contains("NOT_RUN")),
        "a not-run is not a run: {verdict:?}"
    );

    // And a deployment that says nothing about execution never invents a
    // verdict: the absence of a report is not a verification. The
    // endpoint side of this rule is measured in
    // `the_capabilities_offer_exactly_what_the_release_serves`.
}

/// A native PASS without the identity of the client that ran it does not
/// accredit the client (HSP-389, REV-04).
///
/// The guarantee a native case examines is "this declared client binary
/// works against this repository". A result that proves that guarantee
/// has to say **which** client ran and **where**: a `PASS` with no
/// recorded client version, with the version of another client, or with
/// no route exercised is the declaration wearing a green coat — it stays
/// what the registry already declares (support), and the observed
/// verdict says so instead of calling it verification. A `NOT_RUN`, a
/// `FAIL` and the result of another build never verify, and a pass that
/// does carry the identity of the declared client and the route it
/// exercised still verifies: the rule refuses the anonymous, not the
/// run.
///
/// RED by design at the time of the commit: on `d29bd4f` the bare pass
/// verifies, and the strict assertions of this test fail. This commit is
/// **not** the deliverable; the verifier catches up in the next one.
#[test]
fn a_native_pass_without_client_identity_does_not_accredit_the_client() {
    let npm_group = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
    let case = npm_group.cases.first().expect("npm group declares a case");
    let the_observation = |client_version: Option<&str>, route: Option<&str>| CaseObservation {
        suite: case.suite.to_string(),
        case: case.case.to_string(),
        outcome: Outcome::Pass,
        commit: "b1".to_string(),
        client_version: client_version.map(str::to_string),
        route: route.map(str::to_string),
    };

    // A pass with no client version and no route is anonymous: the report
    // says it ran, and says nothing about the client that would have to
    // have run. It does not accredit the client.
    let bare = the_observation(None, None);
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&bare),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified(),
        "a native pass without the identity of the client does not accredit the client: {verdict:?}"
    );
    assert!(
        verdict.reason().is_some_and(
            |reason| reason.contains("no client version") && reason.contains("no route")
        ),
        "the verdict names what the run never recorded: {verdict:?}"
    );

    // The version of ANOTHER client is not the version of the declared
    // client: `pnpm` is not `npm`, whatever it passes for.
    let impersonated = the_observation(Some("pnpm 9.1.0"), Some("/npm/npm-all/left-pad"));
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&impersonated),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified(),
        "the version of another client does not accredit the declared client: {verdict:?}"
    );
    assert!(
        verdict
            .reason()
            .is_some_and(|reason| reason.contains("pnpm 9.1.0")),
        "the verdict names the version that does not name the client: {verdict:?}"
    );

    // A pass with the version but with no route exercised says nothing
    // about where the client actually went: it does not accredit either.
    let unplaced = the_observation(Some("npm 10.8.1"), None);
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&unplaced),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified(),
        "a native pass with no route exercised does not accredit the client: {verdict:?}"
    );

    // And the cell does not stand on an anonymous pass: the cell is
    // verified when every declared case verifies, and this one does not.
    let verdict = verify_cell(&npm_group, std::slice::from_ref(&bare), "b1");
    assert!(
        !verdict.is_verified(),
        "the cell does not verify on an anonymous pass: {verdict:?}"
    );

    // The positive control: the pass that says what ran and where keeps
    // verifying, today and after the rule.
    let identified = the_observation(Some("npm 10.8.1"), Some("/npm/npm-all/left-pad"));
    let verdict = verify_observation(
        case,
        std::slice::from_ref(&identified),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        verdict.is_verified(),
        "a native pass with the declared client's version and the route still verifies: {verdict:?}"
    );

    // And the rule refuses the anonymous, not the run: the same pass of
    // the same shape on a cell whose declared case drives no client
    // binary (`http` for the npm proxy) still verifies — the guarantee
    // that case examines is the wire, and there is no client binary to
    // name. The strictness of the client identity is scoped to the
    // native case, exactly where a client is what is promised.
    let npm_proxy = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Proxy);
    let protocol_case = npm_proxy
        .cases
        .iter()
        .find(|case| case.client == "http")
        .expect("the npm proxy declares its protocol case");
    let bare = CaseObservation {
        suite: protocol_case.suite.to_string(),
        case: protocol_case.case.to_string(),
        outcome: Outcome::Pass,
        commit: "b1".to_string(),
        client_version: None,
        route: None,
    };
    let verdict = verify_observation(
        protocol_case,
        std::slice::from_ref(&bare),
        "b1",
        RepositoryFormat::Npm,
    );
    assert!(
        verdict.is_verified(),
        "a protocol pass is the observation of the wire, and verifies without a client identity: {verdict:?}"
    );
}

/// The wire keeps the three voices apart on a bare pass (HSP-389): the
/// deployment still **serves** the cell (configured availability), the
/// registry still **accredits** it with the native client (declared
/// support), and the observed verdict says **unverified** with the
/// reason that names what the run never recorded. No state swallows
/// another: support does not jump to observed evidence because a report
/// exists, and the missing report of every other cell blocks nothing.
#[tokio::test]
async fn the_wire_says_a_bare_pass_is_support_not_observed_evidence() {
    let npm_group = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
    let case = npm_group.cases.first().expect("npm group declares a case");
    let report = serde_json::json!({
        "commit": "the-build-this-deployment-runs",
        "observations": [{
            "suite": case.suite,
            "case": case.case,
            "outcome": "pass",
            "commit": "the-build-this-deployment-runs",
        }]
    });
    let evidence = ConformanceEvidence {
        report_unreadable: false,
        deployment_commit: Some("the-build-this-deployment-runs".to_string()),
        report: Some(parse_observation_report(&report.to_string()).expect("the report parses")),
    };
    let (app, _tmp) = app_with_evidence(cedar(), Some(evidence)).await;
    let body = the_body(
        app.clone()
            .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
            .await
            .expect("the response"),
    )
    .await;

    let npm = body["declared_formats"]
        .as_array()
        .expect("declared")
        .iter()
        .find(|format| format["name"] == "npm")
        .expect("npm is declared");
    let group = npm["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .find(|operation| operation["mode"] == "group")
        .expect("npm group is declared");

    // Support and availability are untouched by what a report carries.
    assert_eq!(group["accreditation"], "native_client");
    assert_eq!(group["served"], true);

    // The observed verdict refuses the anonymous pass, and says why.
    let block = &group["conformance"];
    assert_eq!(block["verified"], false);
    assert_eq!(block["status"], "unverified");
    assert!(
        block["reason"].as_str().is_some_and(
            |reason| reason.contains("no client version") && reason.contains("no route")
        ),
        "the reason names what the run never recorded: {block}"
    );
    let case_block = block["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|entry| entry["case"] == case.case)
        .expect("the group case is on the wire");
    assert_eq!(case_block["status"], "unverified");
    assert!(
        case_block["client_version"].is_null(),
        "an anonymous pass publishes no client version it never carried"
    );
}

/// The envelope of a report is crossed with its own observations before
/// anything verifies (revision REV-04, matiz H2): the envelope names the
/// build whose run produced **every** observation, so an envelope of one
/// build carrying the results of another is a report that contradicts
/// itself, and a contradictory report verifies nothing — fail-closed,
/// with the same two words on the wire as any other unverified verdict
/// and a reason that names the two builds. A coherent report answers no
/// mismatch and verifies exactly as before.
#[tokio::test]
async fn a_report_whose_envelope_contradicts_its_observations_verifies_nothing() {
    let npm_group = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
    let case = npm_group.cases.first().expect("npm group declares a case");
    let the_report = |envelope: &str, observation: &str| {
        serde_json::json!({
            "commit": envelope,
            "observations": [{
                "suite": case.suite,
                "case": case.case,
                "outcome": "pass",
                "commit": observation,
                "client_version": "npm 10.8.1",
                "route": "/npm/npm-all/left-pad",
            }]
        })
    };

    // The pure contract: a coherent report names no disagreement, and a
    // mixed one names both builds it contradicts itself with.
    let coherent = parse_observation_report(&the_report("b1", "b1").to_string())
        .expect("the coherent report parses");
    assert!(
        envelope_mismatch(&coherent).is_none(),
        "a report whose envelope agrees with its observations says so: {coherent:?}"
    );
    let mixed = parse_observation_report(&the_report("b1", "another-build").to_string())
        .expect("the mixed report parses");
    let disagreement = envelope_mismatch(&mixed).expect("the mixed report contradicts itself");
    assert!(
        disagreement.contains("b1") && disagreement.contains("another-build"),
        "the disagreement names the two builds: {disagreement}"
    );

    // And the deployment that carries the mixed report verifies nothing
    // with it, on the wire: the pass was a pass and had the identity, but
    // the envelope that would vouch for it belongs to nobody the report
    // can agree with. Support and availability stay untouched.
    let evidence = ConformanceEvidence {
        report_unreadable: false,
        deployment_commit: Some("b1".to_string()),
        report: Some(mixed),
    };
    let (app, _tmp) = app_with_evidence(cedar(), Some(evidence)).await;
    let body = the_body(
        app.clone()
            .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
            .await
            .expect("the response"),
    )
    .await;
    let npm = body["declared_formats"]
        .as_array()
        .expect("declared")
        .iter()
        .find(|format| format["name"] == "npm")
        .expect("npm is declared");
    let group = npm["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .find(|operation| operation["mode"] == "group")
        .expect("npm group is declared");
    assert_eq!(group["accreditation"], "native_client");
    assert_eq!(group["served"], true);
    let block = &group["conformance"];
    assert_eq!(block["verified"], false);
    assert_eq!(block["status"], "unverified");
    assert!(
        block["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("envelope") && reason.contains("another-build")),
        "the reason names the contradiction between envelope and observation: {block}"
    );
    let case_block = block["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|entry| entry["case"] == case.case)
        .expect("the group case is on the wire");
    assert_eq!(case_block["status"], "unverified");
    assert!(
        case_block["client_version"].is_null(),
        "a result the envelope never vouches for publishes no client version"
    );
}
