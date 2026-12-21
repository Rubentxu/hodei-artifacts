//! What a client can create.
//!
//! The console has to offer the modalities that the API serves, and it
//! learns them here: the formats and the modalities that can be declared,
//! asked to the API that will have to serve them.
//!
//! It is the API that answers, and not a table of the frontend: a table
//! of the frontend is a second truth about the same thing, and a second
//! truth drifts without anybody noticing. The rule of what a format
//! admits lives in the catalog, and this endpoint is what it says out
//! loud.
//!
//! # The credential is asked for
//!
//! It is asked for, and it is not asked for a permission: what it says
//! is what the service can do, and not what the caller may do. What the
//! caller may do is decided by Cedar, on the resource, when the caller
//! asks for it. But the surface is the console, and the console is of
//! the people who are signed in, and the answer says what this
//! deployment serves.

use std::sync::OnceLock;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_authz::model::ActionId;
use hodei_catalog::{
    ObservationReport, RepositoryFormat, RepositoryMode, Verification, conformance_cell,
    envelope_mismatch, parse_observation_report, verify_cell, verify_observation,
};
use serde_json::Value;

use crate::app_state::AppState;
use crate::handlers::{error_body, the_context};
use crate::openapi::{CONTRACT_VERSION, SERVED_DOCUMENT};

/// What can fail when the capabilities are asked for.
#[derive(Debug)]
pub enum CapabilitiesApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The service cannot answer.
    Unavailable,
}

impl IntoResponse for CapabilitiesApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the capabilities are not available"),
            ),
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

/// Availability of one user-facing deployment capability.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct DeploymentFeatureCapability {
    /// Whether the underlying port/configuration is wired in this deployment.
    pub available: bool,
    /// Why this capability is unavailable, when `available` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl DeploymentFeatureCapability {
    fn from_flag(available: bool, unavailable_reason: &'static str) -> Self {
        Self {
            available,
            reason: (!available).then_some(unavailable_reason),
        }
    }
}

/// One **profile** of the deployment.
///
/// A profile is a capability that is not a physical format: the
/// descriptor registry of MCP publishes documents about other formats and
/// it is served apart from them. It is declared here, in its own list,
/// so that a client that offers what can be created does not offer a
/// repository of a format that does not exist.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ProfileCapability {
    /// The name of the profile.
    pub name: &'static str,
    /// What the profile is.
    pub kind: &'static str,
    /// The dialect the profile speaks.
    pub dialect: &'static str,
    /// Whether this deployment serves the profile.
    pub served: bool,
    /// Conformance accreditation level (`native_client`, `protocol_only`,
    /// `not_supported`).
    pub accreditation: &'static str,
    /// Explicit flag indicating accreditation with a real native CLI
    /// client.
    pub accredited_with_native_client: bool,
    /// Deployment capability keys the profile requires.
    pub requires: Vec<&'static str>,
    /// Why the profile is not served, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<&'static str>,
    /// What the profile does and what it does not do.
    pub note: &'static str,
}

/// The profiles of the deployment, apart from the physical formats.
fn deployment_profiles(wiring: DeploymentWiring) -> Vec<ProfileCapability> {
    let profile = hodei_catalog::mcp::PROFILE;
    let unavailable_reason =
        (!wiring.catalog_writer || !wiring.catalog_reader || !wiring.content_store)
            .then_some("the MCP descriptor registry is not configured in this deployment");
    vec![ProfileCapability {
        name: profile.name,
        kind: profile.kind,
        dialect: profile.dialect,
        served: unavailable_reason.is_none(),
        accreditation: profile.accreditation.wire_str(),
        accredited_with_native_client: profile.accreditation.is_native_client_accredited(),
        // The same capabilities that decide `served`: a `requires` that
        // says one thing and a `served` that decides with another is a
        // contract that lies about itself.
        requires: vec!["catalog_writer", "catalog_reader", "content_store"],
        unavailable_reason,
        note: profile.note,
    }]
}

/// Deployment-level features that affect repository creation or user-facing workflows.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct DeploymentCapabilities {
    /// Whether repositories can be created (`catalog_writer` wired).
    pub repository_creation: DeploymentFeatureCapability,
    /// Whether catalog search is available (`catalog_search` wired).
    pub catalog_search: DeploymentFeatureCapability,
    /// Whether proxy repositories can fetch from upstreams (`proxy_plane` wired).
    pub proxy: DeploymentFeatureCapability,
    /// Whether APT group snapshot persistence is wired (`apt_snapshot_store`).
    pub apt_snapshots: DeploymentFeatureCapability,
    /// Whether RPM proxy snapshot persistence is wired (`rpm_snapshot_store`).
    pub rpm_snapshots: DeploymentFeatureCapability,
    /// Whether the trusted serving channel has a backing trust ledger.
    pub trusted_channel: DeploymentFeatureCapability,
    /// Whether promotions and revocations are wired (`trust_plane` + `trust_ledger`).
    pub promotions: DeploymentFeatureCapability,
    /// Whether short-lived signed URLs (`[signing]`) are configured (required for
    /// Terraform provider mirror archive downloads).
    pub signed_urls: DeploymentFeatureCapability,
    /// Whether OIDC trusted publishers are configured.
    pub trusted_publishers: DeploymentFeatureCapability,
    /// Whether artifact investigations are configured.
    pub investigations: DeploymentFeatureCapability,
    /// Whether the MCP descriptor registry is wired (`catalog_writer` +
    /// `catalog_reader` + `content_store`).
    pub mcp_registry: DeploymentFeatureCapability,
    /// Whether the mirror of the upstream MCP registry is wired: the
    /// deployment declares an upstream to mirror, and it has the catalog
    /// and the content store to keep what it mirrors.
    pub mcp_mirror: DeploymentFeatureCapability,
    /// Whether the declared configuration of a catalog repository can be
    /// read and edited (`catalog_reader` + `catalog_writer`): the redacted
    /// view and the partial, conditional edit.
    pub repository_configuration: DeploymentFeatureCapability,
    /// Whether the review queue of the mirror is readable
    /// (`catalog_reader` + `content_store`): the pending descriptors and
    /// their full detail, which a decision of the review is bound to.
    pub mcp_mirror_review: DeploymentFeatureCapability,
    /// Whether IAM administration is wired
    /// (`security.iam_admin_enabled` with bootstrap): the
    /// `/iam-admin/*` endpoints exist and, with browser login, the
    /// IAM link authority resolves identities. Absent means no IAM
    /// administration surface is mounted.
    pub iam_admin: DeploymentFeatureCapability,
}

/// Operational status of one `(format, mode)` cell in this deployment.
///
/// Separates four distinct facts so clients never confuse them:
/// - `dialect`: the wire protocol spoken by this `(format, mode)`;
/// - `declarable`: whether this release admits creating this `(format, mode)`;
/// - `served`: whether **this deployment** currently serves it (intersection of
///   release support and wired deployment dependencies);
/// - `accreditation` / `accredited_with_native_client`: whether conformance
///   evidence includes a real native client (`native_client`), protocol-only
///   suites (`protocol_only`), or is unsupported (`not_supported`).
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ModeCapability {
    /// The modality name (`hosted`, `proxy`, `group`).
    pub mode: &'static str,
    /// The protocol dialect spoken by this `(format, mode)` combination.
    pub dialect: &'static str,
    /// Whether this `(format, mode)` is declarable in this release.
    pub declarable: bool,
    /// Whether this deployment currently serves this `(format, mode)`.
    pub served: bool,
    /// Conformance accreditation level (`native_client`, `protocol_only`, `not_supported`).
    pub accreditation: &'static str,
    /// Explicit flag indicating accreditation with a real native CLI client.
    pub accredited_with_native_client: bool,
    /// Explicit flag indicating that this `(format, mode)` is experimental
    /// (omitted when false so stable entries stay compact).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
    /// Deployment capability keys required by this operation, when any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<&'static str>,
    /// Explicit reason when a release-declarable modality cannot be served by
    /// this deployment due to a missing dependency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<&'static str>,
    /// Additional operational note or limit from the catalog registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    /// Whether the **observed** conformance evidence of this deployment
    /// verifies this cell's declared cases **on this deployment's own
    /// build**. Present only when the deployment declares what it knows
    /// about execution results (a build commit and/or a conformance
    /// report); a deployment that says nothing about execution omits the
    /// field, and a result of another build, a `NOT_RUN`, or a failure
    /// never appears as verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conformance: Option<CellConformance>,
}

/// The observed conformance verdict for one `(format, mode)` cell.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct CellConformance {
    /// The build of this deployment the verification was asked about, when
    /// the deployment declares one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_commit: Option<String>,
    /// Whether every declared case of the cell has a recorded `PASS` on
    /// exactly this deployment's build.
    pub verified: bool,
    /// `verified` or `unverified`.
    pub status: &'static str,
    /// Why the cell is not verified, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// One entry per concrete case the cell declares.
    pub cases: Vec<CaseConformance>,
}

/// The observed conformance verdict for one declared case.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct CaseConformance {
    /// The suite that holds the case.
    pub suite: &'static str,
    /// The test function of the case.
    pub case: &'static str,
    /// The client the case drives (`npm`, `mvn`, `curl`, ...).
    pub client: &'static str,
    /// The modality the case exercises.
    pub modality: &'static str,
    /// `verified` or `unverified`.
    pub status: &'static str,
    /// Why the case is not verified, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The client version the verifying (or recorded) run reported, when
    /// the report carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    /// The route the run exercised, when the report carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// One operation of the served contract, and what the server asks for it.
///
/// The identity, the path and the schemas are read from the served document
/// itself, so they cannot drift from the contract the deployment serves. The
/// conditions are the gates the router runs in front of the handler. The
/// entry declares what the server will require; it never grants anything:
/// the authorization is decided by the server, on the resource, when the
/// caller asks for it, and no annotation of this list substitutes it.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct OperationAction {
    /// The operationId of the served contract, exactly as the document carries it.
    pub operation_id: String,
    /// The HTTP method of the operation.
    pub method: String,
    /// The path template of the operation, placeholders included.
    pub path: String,
    /// The URL of the operation with the runtime prefix: the origin the
    /// request came through, or the public base the deployment declares.
    /// When neither can be resolved, the prefix is the caller's own and the
    /// href is the plain path. The placeholders stay as they are: the href
    /// names the operation, never one concrete resource.
    pub href: String,
    /// The surface the operation lives in (`admin`, `tenant` or `public`).
    pub profile: &'static str,
    /// The version of the contract the operation belongs to.
    pub contract_version: String,
    /// What the server requires before the handler runs.
    pub conditions: ActionConditions,
    /// The component schemas the contract declares for the operation, when
    /// it declares any; an operation whose body or answer the contract
    /// describes without a named component omits the side.
    pub schema: ActionSchemas,
    /// The bounds the server applies to the operation, when it applies any.
    pub limits: ActionLimits,
}

/// What the server requires of a caller before the handler of an operation runs.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ActionConditions {
    /// The credential the operation asks for: `bearer` or `none`.
    pub credential: &'static str,
    /// The Cedar action the server asks, when it asks one, in the exact
    /// form the authorizer evaluates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cedar_action: Option<String>,
    /// What the Cedar decision is made on, when a decision is asked. The
    /// administrative surface is decided on the HRN the gate derives from
    /// the method and the route -- in full,
    /// `hrn:hodei:admin:global:{cuenta verificada}:AdminApi/{metodo}-{ruta}`,
    /// of which this field carries the resource fragment. Everything else
    /// is decided on the HRN the handler resolves from the request (the
    /// repository, the artifact, the subjects), named by its shape here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cedar_resource: Option<String>,
    /// The configuration gate that closes the surface when it is disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_gate: Option<&'static str>,
    /// The deployment features the operation needs to be served; what each
    /// key means is what `deployment` says about the same key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deployment_features: Vec<&'static str>,
    /// What a single field of the conditions cannot say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}

/// The component schemas of the served contract that describe one operation.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ActionSchemas {
    /// The component schemas of the request body, when the contract names any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub request: Vec<String>,
    /// The component schemas of the success answer, when the contract names any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub response: Vec<String>,
}

/// The bounds the server applies to one operation.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ActionLimits {
    /// The most bytes of a request body the server reads: the bound the
    /// route enforces itself, or the framework default every body carries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_max_bytes: Option<u64>,
    /// The largest page the handler serves, when the operation is a page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_max: Option<u64>,
}

/// What this deployment knows about **observed** conformance results.
///
/// This is the observed side, kept strictly apart from the declared
/// registry: the registry says which cases exist, and this says which of
/// them were seen running. A deployment that declares neither a build
/// commit nor a report says nothing about execution, and the capabilities
/// answer stays exactly as it was before this existed.
#[derive(Debug, Clone, Default)]
pub struct ConformanceEvidence {
    /// The build this deployment runs, when it declares one
    /// (`HODEI_DEPLOYMENT_COMMIT`). Without it no recorded result can be
    /// attributed to this deployment, so nothing is verified.
    pub deployment_commit: Option<String>,
    /// The conformance run this deployment carries, when it records one
    /// (`HODEI_CONFORMANCE_REPORT` names the JSON file of
    /// [`hodei_catalog::ObservationReport`]). A report of another build is
    /// carried as it is and verifies nothing here.
    pub report: Option<ObservationReport>,
    /// Whether the deployment **declared** a report that could not be
    /// read (a missing file, a non-JSON one, a self-contradictory one).
    /// It changes no verdict — a report that cannot be read verifies
    /// nothing, exactly like an absent one — and it is said in the
    /// reason, so a configured-but-broken report does not masquerade as
    /// a deployment that never spoke of reports.
    pub report_unreadable: bool,
}

impl ConformanceEvidence {
    /// Whether this deployment says nothing about execution at all.
    fn is_silent(&self) -> bool {
        self.deployment_commit.is_none() && self.report.is_none()
    }

    /// What the environment of this process declares, best effort: an
    /// unset variable or an unreadable report is a deployment that says
    /// nothing, and a deployment that says nothing verifies nothing. A
    /// report that is **declared** but cannot be read is remembered as
    /// such: it verifies nothing all the same, and the reason says what
    /// happened to it instead of pretending no report was ever named.
    pub(crate) fn from_environment() -> Self {
        let deployment_commit = std::env::var("HODEI_DEPLOYMENT_COMMIT")
            .ok()
            .filter(|commit| !commit.is_empty());
        let declared = std::env::var("HODEI_CONFORMANCE_REPORT")
            .ok()
            .filter(|path| !path.is_empty());
        let report = declared
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| parse_observation_report(&text).ok());
        let report_unreadable = report.is_none() && declared.is_some();
        Self {
            deployment_commit,
            report,
            report_unreadable,
        }
    }
}

/// The observed verdict of one cell, per declared case, for this
/// deployment's build. A result of another build, a `NOT_RUN` and a
/// failure are said as what they are, never shown as verification.
fn cell_conformance(
    cell: &hodei_catalog::ConformanceCell,
    evidence: Option<&ConformanceEvidence>,
) -> Option<CellConformance> {
    let evidence = evidence?;
    if cell.cases.is_empty() {
        return None;
    }
    let deployment_commit = evidence.deployment_commit.clone();
    let observations = evidence
        .report
        .as_ref()
        .map(|report| report.observations.as_slice())
        .unwrap_or(&[]);
    // The envelope of the carried report is crossed with its own
    // observations before anything verifies: an envelope that names one
    // build while its observations belong to another is a report that
    // contradicts itself, and a contradictory report verifies nothing —
    // fail-closed, with the same two words on the wire as any other
    // unverified verdict.
    let the_envelope = evidence.report.as_ref().and_then(envelope_mismatch);
    let the_reason_of = |evidence: &ConformanceEvidence| match (
        evidence.deployment_commit.as_deref(),
        evidence.report.is_some(),
    ) {
        (None, false) => {
            "this deployment declares no build commit and records no conformance report: nothing is verified here"
        }
        (None, true) => {
            "this deployment declares no build commit: the recorded results cannot be attributed to it"
        }
        (Some(_), false) if evidence.report_unreadable => {
            "a conformance report is declared in this deployment, but it cannot be read: a report that cannot be read verifies nothing, and the cases stay declared, not observed"
        }
        (Some(_), false) => {
            "no conformance execution report is recorded in this deployment: the cases are declared, not observed here"
        }
        // A declared commit with a carried report is decided by
        // `verify_cell` above; this arm only exists so the match is total,
        // and it answers with what it would say about nothing to verify.
        (Some(_), true) => {
            "the observed results could not be attributed to this deployment: nothing is verified here"
        }
    };
    let verdict = if let Some(reason) = &the_envelope {
        Verification::Unverified {
            reason: reason.clone(),
        }
    } else {
        match (deployment_commit.as_deref(), evidence.report.is_some()) {
            (Some(commit), true) => verify_cell(cell, observations, commit),
            _ => Verification::Unverified {
                reason: the_reason_of(evidence).to_string(),
            },
        }
    };
    let mut cases = Vec::with_capacity(cell.cases.len());
    for case in cell.cases {
        let case_verdict = if let Some(reason) = &the_envelope {
            Verification::Unverified {
                reason: reason.clone(),
            }
        } else {
            match deployment_commit.as_deref() {
                None => Verification::Unverified {
                    reason: the_reason_of(evidence).to_string(),
                },
                // The slice goes in whole: `verify_observation` fails
                // closed on an empty build, an absent result, a
                // reference the report observes more than once, and a
                // native pass whose run never named the client that ran
                // it or the route it exercised.
                Some(commit) => verify_observation(case, observations, commit, cell.format),
            }
        };
        cases.push(CaseConformance {
            suite: case.suite,
            case: case.case,
            client: case.client,
            modality: case.modality,
            status: case_verdict.as_str(),
            reason: case_verdict.reason().map(str::to_string),
            client_version: match &case_verdict {
                Verification::Verified { client_version, .. } => client_version.clone(),
                Verification::Unverified { .. } => None,
            },
            route: match &case_verdict {
                Verification::Verified { route, .. } => route.clone(),
                Verification::Unverified { .. } => None,
            },
        });
    }
    Some(CellConformance {
        deployment_commit,
        verified: verdict.is_verified(),
        status: verdict.as_str(),
        reason: verdict.reason().map(str::to_string),
        cases,
    })
}

/// What a format admits.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct FormatCapability {
    /// The name of the format, the one that goes on the wire.
    pub name: &'static str,
    /// Explicit flag indicating that this format is experimental in this
    /// release (omitted when false so stable formats stay compact).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
    /// The modalities that **this deployment** currently serves and allows
    /// creating (preserved for backward compatibility with existing clients).
    pub modes: Vec<&'static str>,
    /// Detailed per-modality operational capabilities (dialect, declarable,
    /// served, native-client accreditation, and deployment prerequisites).
    pub operations: Vec<ModeCapability>,
}

/// What can be created and operated in this deployment.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct Capabilities {
    /// The formats that this deployment serves and allows creating, with their
    /// currently served modalities and operational details.
    pub formats: Vec<FormatCapability>,
    /// Complete matrix over every format in the catalog vocabulary. Each
    /// operation separately states release support, deployment availability,
    /// and conformance accreditation.
    pub declared_formats: Vec<FormatCapability>,
    /// The profiles of the deployment: the capabilities that are not
    /// physical formats.
    pub profiles: Vec<ProfileCapability>,
    /// Deployment-level capabilities wired in this instance.
    pub deployment: DeploymentCapabilities,
    /// Every operation of the served contract, with the conditions the
    /// server applies to it. The list says what the server will require;
    /// it never grants anything: what the caller may do is decided by the
    /// server, on the resource, when the caller asks for it.
    pub actions: Vec<OperationAction>,
    /// The canonical public base URL declared by the deployment, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
}

/// Pure snapshot of which optional deployment dependencies are wired in an
/// [`AppState`], shared between capability discovery and repository creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeploymentWiring {
    pub catalog_writer: bool,
    pub catalog_reader: bool,
    pub catalog_search: bool,
    pub proxy_plane: bool,
    pub apt_snapshot_store: bool,
    pub rpm_snapshot_store: bool,
    pub trust_ledger: bool,
    pub trust_plane: bool,
    pub signed_urls: bool,
    pub publishers: bool,
    pub investigation: bool,
    /// Whether the router mounts the investigation routes. The port
    /// alone does not make the feature consumable: without the mount
    /// every call to it answers 404, so the declared availability
    /// requires both.
    pub investigation_api_enabled: bool,
    pub content_store: bool,
    pub mcp_mirror: bool,
    /// Whether the IAM administration authority is wired. The
    /// endpoints alone do not make the feature consumable: without
    /// the authority every route answers 404, so the declared
    /// availability requires the wiring.
    pub iam_admin: bool,
}

impl DeploymentWiring {
    pub(crate) fn from_state(state: &AppState) -> Self {
        Self {
            catalog_writer: state.catalog_writer.is_some(),
            catalog_reader: state.catalog_reader.is_some(),
            catalog_search: state.catalog_search.is_some(),
            proxy_plane: state.proxy_plane.is_some(),
            apt_snapshot_store: state.apt_snapshot_store.is_some(),
            rpm_snapshot_store: state.rpm_snapshot_store.is_some(),
            trust_ledger: state.trust_ledger.is_some(),
            trust_plane: state.trust_plane.is_some(),
            signed_urls: state.signed_urls.is_configured(),
            publishers: state.publishers.is_some(),
            investigation: state.investigation.is_some(),
            investigation_api_enabled: state.investigation_api_enabled,
            content_store: state.content_store.is_some(),
            mcp_mirror: state.mirror.is_some(),
            iam_admin: state.iam_admin().is_some(),
        }
    }
}

/// Why `signed_urls` is unavailable, shared by the deployment feature and the
/// cells that need it —the `(terraform, proxy)` one and the `(hf, hosted)`
/// one— so that the two never drift apart.
///
/// It is public so that the guard of the console fixture can tie the text the
/// fixture shows to this one, and not to a copy of it.
pub const SIGNED_URLS_UNAVAILABLE_REASON: &str = "no signing key is configured in [signing]; the URLs that carry no credential require signing keys";

/// Pure check for whether a release-supported `(format, mode)` is blocked by a
/// missing deployment dependency.
pub(crate) fn unavailable_reason_for(
    wiring: DeploymentWiring,
    format: RepositoryFormat,
    mode: RepositoryMode,
) -> Option<&'static str> {
    if !wiring.catalog_writer {
        return Some("catalog writer is not configured in this deployment");
    }
    if mode == RepositoryMode::Proxy && !wiring.proxy_plane {
        return Some("proxy plane is not configured in this deployment");
    }
    if format == RepositoryFormat::Apt
        && mode == RepositoryMode::Group
        && !wiring.apt_snapshot_store
    {
        return Some("apt group snapshot store is not configured in this deployment");
    }
    if format == RepositoryFormat::Rpm
        && mode == RepositoryMode::Proxy
        && !wiring.rpm_snapshot_store
    {
        return Some("rpm proxy snapshot store is not configured in this deployment");
    }
    if format == RepositoryFormat::Terraform && mode == RepositoryMode::Proxy && !wiring.signed_urls
    {
        // The mirror downloads provider archives with a credential-less client,
        // so without the signing ring it cannot serve the operation it claims:
        // the version document would answer 503 on every read. It is not
        // offered as served and its creation is refused, like every other
        // deployment-gated cell.
        return Some(SIGNED_URLS_UNAVAILABLE_REASON);
    }
    if format == RepositoryFormat::Hf && mode == RepositoryMode::Hosted && !wiring.signed_urls {
        // The bytes of an object of the model travel with no credential: the
        // URL of the upload IS the credential, and it is signed. Without the
        // signing ring the publication cannot be served, and it is not
        // offered as served.
        return Some(SIGNED_URLS_UNAVAILABLE_REASON);
    }
    None
}

/// Single shared check for whether a release-supported `(format, mode)` is
/// blocked by a missing deployment dependency.
///
/// Consumed by both `GET /api/v1/capabilities` and
/// `POST /api/v1/catalog/repositories` so discovery and creation never diverge.
pub(crate) fn deployment_unavailable_reason(
    state: &AppState,
    format: RepositoryFormat,
    mode: RepositoryMode,
) -> Option<&'static str> {
    unavailable_reason_for(DeploymentWiring::from_state(state), format, mode)
}

/// Single shared check for whether a repository may declare the `trusted` serve
/// channel in this deployment.
pub(crate) fn trusted_channel_unavailable_reason(state: &AppState) -> Option<&'static str> {
    if state.trust_ledger.is_none() {
        return Some("trust ledger is not configured in this deployment");
    }
    None
}

/// The deployment features a cell of the matrix needs to be served.
///
/// It takes the format and the modality of one cell of the matrix, and it
/// returns the names of the deployment features that cell needs: the ones
/// the capabilities answer lists in `requires`. The list is empty for a
/// cell that is not served, and it is empty for a served cell that needs
/// nothing.
///
/// It cannot fail and has no side effect: the names are constants of the
/// registry.
///
/// This is the truth of the `requires` field of the capabilities answer:
/// a client that reads the matrix has to learn the same list the API
/// answers, and the guard of the console fixture ties its own list to
/// this one so that the two cannot drift apart.
pub fn required_deployment_features(
    format: RepositoryFormat,
    mode: RepositoryMode,
) -> Vec<&'static str> {
    let mut requires = Vec::new();
    if !format.supports(&mode) {
        return requires;
    }
    if mode == RepositoryMode::Proxy {
        requires.push("proxy");
    }
    if format == RepositoryFormat::Apt && mode == RepositoryMode::Group {
        requires.push("apt_snapshots");
    }
    if format == RepositoryFormat::Rpm && mode == RepositoryMode::Proxy {
        requires.push("rpm_snapshots");
    }
    if format == RepositoryFormat::Terraform && mode == RepositoryMode::Proxy {
        requires.push("signed_urls");
    }
    if format == RepositoryFormat::Hf && mode == RepositoryMode::Hosted {
        // The upload of the bytes travels with no credential: the URL is
        // signed, and without a key there is no publication.
        requires.push("signed_urls");
    }
    requires
}

fn mode_capability(
    wiring: DeploymentWiring,
    format: RepositoryFormat,
    mode: RepositoryMode,
    evidence: Option<&ConformanceEvidence>,
) -> ModeCapability {
    let cell = conformance_cell(format, mode);
    let unavailable_reason = if cell.declarable {
        unavailable_reason_for(wiring, format, mode)
    } else {
        None
    };
    let served = cell.served && unavailable_reason.is_none();
    let note = (!cell.note.is_empty()).then_some(cell.note);
    let conformance = cell
        .served
        .then(|| cell_conformance(&cell, evidence))
        .flatten();
    ModeCapability {
        mode: mode.as_str(),
        dialect: cell.dialect,
        declarable: cell.declarable,
        served,
        accreditation: cell.status.wire_str(),
        accredited_with_native_client: cell.status.is_native_client_accredited(),
        experimental: format.is_experimental(),
        requires: required_deployment_features(format, mode),
        unavailable_reason,
        note,
        conformance,
    }
}

fn deployment_capabilities(wiring: DeploymentWiring) -> DeploymentCapabilities {
    DeploymentCapabilities {
        repository_creation: DeploymentFeatureCapability::from_flag(
            wiring.catalog_writer,
            "catalog writer is not configured in this deployment",
        ),
        catalog_search: DeploymentFeatureCapability::from_flag(
            wiring.catalog_search,
            "catalog search is not configured in this deployment",
        ),
        proxy: DeploymentFeatureCapability::from_flag(
            wiring.proxy_plane,
            "proxy plane is not configured in this deployment",
        ),
        apt_snapshots: DeploymentFeatureCapability::from_flag(
            wiring.apt_snapshot_store,
            "apt group snapshot store is not configured in this deployment",
        ),
        rpm_snapshots: DeploymentFeatureCapability::from_flag(
            wiring.rpm_snapshot_store,
            "rpm proxy snapshot store is not configured in this deployment",
        ),
        trusted_channel: DeploymentFeatureCapability::from_flag(
            wiring.trust_ledger,
            "trust ledger is not configured in this deployment",
        ),
        promotions: DeploymentFeatureCapability::from_flag(
            wiring.trust_plane && wiring.trust_ledger,
            "trust promotion plane is not configured in this deployment",
        ),
        signed_urls: DeploymentFeatureCapability::from_flag(
            wiring.signed_urls,
            SIGNED_URLS_UNAVAILABLE_REASON,
        ),
        trusted_publishers: DeploymentFeatureCapability::from_flag(
            wiring.publishers,
            "trusted publishers are not configured in this deployment",
        ),
        investigations: DeploymentFeatureCapability::from_flag(
            wiring.investigation && wiring.investigation_api_enabled,
            "artifact investigations are not configured in this deployment",
        ),
        mcp_registry: DeploymentFeatureCapability::from_flag(
            wiring.catalog_writer && wiring.catalog_reader && wiring.content_store,
            "the MCP descriptor registry is not configured in this deployment",
        ),
        // The mirror of the upstream registry is a deployment that
        // **declares** an upstream to mirror and has the catalog and the
        // content store to keep what it mirrors. A deployment without an
        // upstream declared does not mirror, and it says so instead of
        // mirroring nothing and saying it did.
        mcp_mirror: DeploymentFeatureCapability::from_flag(
            wiring.mcp_mirror
                && wiring.catalog_writer
                && wiring.catalog_reader
                && wiring.content_store,
            "the MCP registry mirror is not configured in this deployment",
        ),
        // The configuration surface reads the repository and writes its
        // declared settings: it needs both ports of the catalog.
        repository_configuration: DeploymentFeatureCapability::from_flag(
            wiring.catalog_reader && wiring.catalog_writer,
            "the catalog of repositories is not configured in this deployment",
        ),
        // The review queue reads the records the synchronization kept and
        // the documents beside them: it needs the catalog and the content
        // store, and it does not need the upstream to be reachable now.
        mcp_mirror_review: DeploymentFeatureCapability::from_flag(
            wiring.catalog_reader && wiring.content_store,
            "the catalog and the content store are not configured in this deployment",
        ),
        iam_admin: DeploymentFeatureCapability::from_flag(
            wiring.iam_admin,
            "IAM administration is not configured in this deployment",
        ),
    }
}

/// The kind of surface an operation lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// Behind the administrative gate of the router: the configuration
    /// switch, the credential and the `AccessAdminApi` decision of Cedar.
    Admin,
    /// Authenticated by the handler; some of these ask Cedar for a decision
    /// of their own, on the resource the request names.
    Tenant,
    /// Served without a credential.
    Public,
}

/// The body bound every route carries unless a route enforces its own: the
/// framework default the router does not raise for the JSON plane.
const FRAMEWORK_BODY_LIMIT: u64 = 2 * 1024 * 1024;

/// The gate one operation of the served contract runs through, as the
/// router and the handlers enforce it. The table is paired with the served
/// document by `operation_id`, and a test keeps the two in both directions:
/// every operation of the contract names its gate here, and no entry names
/// an operation the contract does not carry. A drift between the two is
/// red, never a silent hole in the list.
struct OperationGate {
    operation_id: &'static str,
    surface: Surface,
    /// The Cedar action the handler asks, when it asks one. The
    /// administrative surface is decided at the gate, not in the handler,
    /// and its action is named by `Surface::Admin` itself.
    cedar: Option<fn() -> ActionId>,
    /// What the Cedar decision is made on, when a decision is asked. The
    /// administrative resource is derived from the method and the route,
    /// so it is filled in from them and stays empty here.
    cedar_resource: Option<&'static str>,
    config_gate: Option<&'static str>,
    deployment_features: &'static [&'static str],
    note: Option<&'static str>,
    /// A body bound the route enforces itself, instead of the framework default.
    body_limit_override: Option<u64>,
    /// The largest page the handler serves.
    page_max: Option<u64>,
}

/// The body bound of the policy studio: the route layer enforces it on every
/// revision the studio keeps, because a policy document is small and a
/// revision is stored forever.
const STUDIO_BODY_LIMIT_BYTES: u64 = 512 * 1024;

/// One gate of the table, with every field said out loud: a table of
/// constants cannot call builders, and a full parameter list leaves nothing
/// implicit to drift.
#[allow(clippy::too_many_arguments)]
const fn gate(
    operation_id: &'static str,
    surface: Surface,
    cedar: Option<fn() -> ActionId>,
    cedar_resource: Option<&'static str>,
    config_gate: Option<&'static str>,
    deployment_features: &'static [&'static str],
    note: Option<&'static str>,
    body_limit_override: Option<u64>,
    page_max: Option<u64>,
) -> OperationGate {
    OperationGate {
        operation_id,
        surface,
        cedar,
        cedar_resource,
        config_gate,
        deployment_features,
        note,
        body_limit_override,
        page_max,
    }
}

/// The gates of the 98 operations the served contract announces. The Cedar
/// actions come from `crate::actions`, so the wire carries the same uid the
/// authorizer evaluates and cannot rename an action behind its back.
static GATES: &[OperationGate] = &[
    // --- The administrative surface: the gate of the router asks the
    // configuration switch, the credential and the AccessAdminApi decision
    // on the resource it derives from the method and the route.
    gate("get_metrics", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("build_schema", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("load_schema", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("register_iam_schema", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("validate_policy", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("evaluate_policies", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("create_policy", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("list_policies", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("get_policy", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("update_policy", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("delete_policy", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("evaluate_iam_policies", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("plan", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("sweep", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("list_holds", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("place_hold", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("release_hold", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("accept", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("list_intents", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, Some(500)),
    gate("report", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("migrations_inventory", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("migrations_import", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("playground_evaluate", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("load_policy_studio_revision", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("get_policy_studio_head", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("get_policy_studio_history", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, Some(200)),
    gate("list_mirror_descriptors", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    gate("operations_show", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    // The audit source state is deployment-wide counts, not one account's
    // own data, so it shares the administrative surface of the process
    // metrics and the operation consultation: the router gate asks the
    // switch, the credential and the AccessAdminApi decision on the
    // route's resource before the handler runs.
    gate("list_audit_sources", Surface::Admin, None, None, Some("admin_api_enabled"), &[], None, None, None),
    // The conditional IAM administration surface: behind the same
    // administrative gate, and mounted only when the IAM authority is
    // wired -- the deployment feature `iam_admin`. Unwired, the
    // routes do not exist (404 under the nest). The service then
    // checks the specific `iam` action on the concrete target (the
    // audit read: `iam/QueryAudit` on the caller's account audit
    // resource), on top of the gate's AccessAdminApi decision cited
    // here. The 13 mutations additionally require the
    // Idempotency-Key and X-Expected-Revision headers the contract
    // declares; the audit read requires neither.
    gate(
        "create_identity",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "link_identity",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "suspend_identity",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "reinstate_identity",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "create_group",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "add_membership",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "remove_membership",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "assign_policy",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "unassign_policy",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "define_role",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "assign_role",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "unassign_role",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "deactivate_role",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks the specific iam action on the target. Mutation: requires Idempotency-Key and X-Expected-Revision headers."),
        None,
        None,
    ),
    gate(
        "audit_trail",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &["iam_admin"],
        Some("Conditional surface: mounted only with the IAM authority wired (deployment feature iam_admin); behind the administrative gate the service also checks iam/QueryAudit on the caller's account audit resource. Read-only: requires no mutation headers."),
        None,
        None,
    ),
    gate(
        "save_policy_studio_revision",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &[],
        None,
        Some(STUDIO_BODY_LIMIT_BYTES),
        None,
    ),
    gate(
        "validate_policy_studio_draft",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &[],
        None,
        Some(STUDIO_BODY_LIMIT_BYTES),
        None,
    ),
    gate(
        "simulate_policy_studio",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &[],
        None,
        Some(STUDIO_BODY_LIMIT_BYTES),
        None,
    ),
    gate(
        "activate_policy_studio_revision",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &[],
        None,
        Some(STUDIO_BODY_LIMIT_BYTES),
        None,
    ),
    gate(
        "rollback_policy_studio_revision",
        Surface::Admin,
        None,
        None,
        Some("admin_api_enabled"),
        &[],
        None,
        Some(STUDIO_BODY_LIMIT_BYTES),
        None,
    ),
    // --- The tenant surface: each handler asks for the credential, and the
    // ones that ask Cedar name the action and the resource it decides on.
    gate("get_usage", Surface::Tenant, None, None, None, &[], None, None, None),
    gate("get_capabilities", Surface::Tenant, None, None, None, &[], None, None, None),
    // The durable audit history: the handler asks for the credential and
    // reads only the caller's own account, like the usage ledger above;
    // no Cedar action is asked, and the page is capped at 100. (The audit
    // source state is deployment-wide and lives on the administrative
    // surface declared above.)
    gate("list_audit_events", Surface::Tenant, None, None, None, &[], None, None, Some(100)),
    // The registered artifact transfer use: the handler asks for the
    // credential and snapshots only the caller's own triple, like the
    // usage ledger above; no Cedar action is asked. No page is served:
    // the answer is the retained windows of one triple, bounded by the
    // registry retention itself, so no page_max is declared.
    gate("get_artifact_usage", Surface::Tenant, None, None, None, &[], None, None, None),
    // The contextual risk assessment: the handler asks for the
    // credential and reads only a subject of the caller's own account
    // (another account's subject answers unmeasured, its tenant never
    // read), like the usage ledger above; no Cedar action is asked,
    // and the read decides nothing.
    gate("get_risk_assessment", Surface::Tenant, None, None, None, &[], None, None, None),
    // The admitted runtime observations: the handler asks for the
    // credential and reads only an artifact of the caller's own
    // account (a foreign artifact answers the same honest empty,
    // its tenant never read), like the risk assessment above; no
    // Cedar action is asked, and the read admits and withdraws
    // nothing.
    gate("get_runtime_observations", Surface::Tenant, None, None, None, &[], None, None, None),
    gate(
        "list_repositories",
        Surface::Tenant,
        Some(crate::actions::read_repository),
        Some("each repository of the account, one by one"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "create_catalog_repository",
        Surface::Tenant,
        Some(crate::actions::create_repository),
        Some("the proposed repository Hrn"),
        None,
        &["catalog_writer"],
        Some(
            "declaring tags, admission or a freeze in the body also requires ManageRepositoryTags, ManageRepositoryAdmission or ManageRepositoryFreeze; the served modalities of the chosen (format, mode) apply as the matrix of the formats says",
        ),
        Some(1024 * 1024),
        None,
    ),
    gate(
        "get_catalog_repository_configuration",
        Surface::Tenant,
        Some(crate::actions::manage_repository_configuration),
        Some("the named repository"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "patch_catalog_repository_configuration",
        Surface::Tenant,
        Some(crate::actions::manage_repository_configuration),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(64 * 1024),
        None,
    ),
    gate(
        "put_repository_freeze",
        Surface::Tenant,
        Some(crate::actions::manage_repository_freeze),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(64 * 1024),
        None,
    ),
    gate(
        "delete_repository_freeze",
        Surface::Tenant,
        Some(crate::actions::manage_repository_freeze),
        Some("the named repository"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "get_capsule",
        Surface::Tenant,
        Some(crate::actions::read_capsule),
        Some("the artifact Hrn named in the query"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "search_catalog",
        Surface::Tenant,
        Some(crate::actions::download_asset),
        Some("each repository of the account, one by one"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "get_package_detail",
        Surface::Tenant,
        Some(crate::actions::download_asset),
        Some("the named repository"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "provenance",
        Surface::Tenant,
        Some(crate::actions::download_asset),
        Some("the repository the digest belongs to"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "exchange",
        Surface::Tenant,
        None,
        None,
        None,
        &["trusted_publishers"],
        Some(
            "the credential is the OIDC ID token of the workload, carried as Bearer; no Cedar decision is asked for the exchange itself",
        ),
        None,
        None,
    ),
    gate(
        "list",
        Surface::Tenant,
        Some(crate::actions::manage_trusted_publishers),
        Some("the named repository"),
        None,
        &["trusted_publishers"],
        None,
        None,
        None,
    ),
    gate(
        "put_publisher",
        Surface::Tenant,
        Some(crate::actions::manage_trusted_publishers),
        Some("the named repository"),
        None,
        &["trusted_publishers"],
        None,
        None,
        None,
    ),
    gate(
        "delete_publisher",
        Surface::Tenant,
        Some(crate::actions::manage_trusted_publishers),
        Some("the named repository"),
        None,
        &["trusted_publishers"],
        None,
        None,
        None,
    ),
    gate(
        "create",
        Surface::Tenant,
        Some(crate::actions::manage_dependency_freeze),
        Some("the origin repository of the freeze"),
        None,
        &[],
        None,
        Some(16 * 1024),
        None,
    ),
    gate(
        "unpin",
        Surface::Tenant,
        Some(crate::actions::manage_dependency_freeze),
        Some("the origin repository of the freeze, when it still exists"),
        None,
        &[],
        Some(
            "when the origin repository is gone or its manifest cannot be read, only the principal that created the freeze may release it; anyone else needs the administrative hold release",
        ),
        Some(4 * 1024),
        None,
    ),
    gate(
        "manifest",
        Surface::Tenant,
        Some(crate::actions::download_asset),
        Some("the origin repository of the freeze"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "diff_freezes",
        Surface::Tenant,
        Some(crate::actions::explore_repository_history),
        Some("the repository of the two freezes"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "ingest",
        Surface::Tenant,
        Some(crate::actions::ingest_execution_receipt),
        Some("the repository of the artifact"),
        None,
        &[],
        None,
        Some(16 * 1024),
        None,
    ),
    gate(
        "repair",
        Surface::Tenant,
        Some(crate::actions::manage_storage_repair),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(4 * 1024),
        None,
    ),
    gate(
        "storage_migrate",
        Surface::Tenant,
        Some(crate::actions::manage_storage_migration),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(32 * 1024),
        None,
    ),
    gate(
        "storage_relocate",
        Surface::Tenant,
        Some(crate::actions::manage_storage_relocation),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(32 * 1024),
        None,
    ),
    gate(
        "storage_tiering_advice",
        Surface::Tenant,
        Some(crate::actions::explore_storage_tiering),
        Some("the named repository"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "storage_tiering_plans",
        Surface::Tenant,
        Some(crate::actions::explore_storage_tiering),
        Some("the named repository"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "storage_tiering_plan",
        Surface::Tenant,
        Some(crate::actions::manage_storage_tiering_plans),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(32 * 1024),
        None,
    ),
    gate(
        "storage_placement",
        Surface::Tenant,
        Some(crate::actions::place_storage_tiering),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(8 * 1024),
        None,
    ),
    gate(
        "trust_reevaluation",
        Surface::Tenant,
        Some(crate::actions::manage_trust_reevaluation),
        Some("the named repository"),
        None,
        &[],
        None,
        Some(4 * 1024),
        None,
    ),
    gate(
        "verify",
        Surface::Tenant,
        Some(crate::actions::verify_trust_passport),
        Some("the repository named in the query"),
        None,
        &[],
        Some(
            "the body ceiling is the one the configured passport verifier allows (its max_document_bytes, in base64 headroom); without a verifier the operation refuses before the body is read",
        ),
        None,
        None,
    ),
    gate(
        "show",
        Surface::Tenant,
        Some(crate::actions::manage_mirror_metadata),
        Some("the repository and distribution named in the request"),
        None,
        &[],
        None,
        None,
        None,
    ),
    gate(
        "reset",
        Surface::Tenant,
        Some(crate::actions::manage_mirror_metadata),
        Some("the repository and distribution named in the request"),
        None,
        &[],
        None,
        Some(4 * 1024),
        None,
    ),
    gate(
        "promote",
        Surface::Tenant,
        Some(crate::actions::promote_asset),
        Some("the named repository"),
        None,
        &["promotions"],
        None,
        Some(64 * 1024),
        None,
    ),
    gate(
        "revoke",
        Surface::Tenant,
        Some(crate::actions::revoke_promotion),
        Some("the named repository"),
        None,
        &["promotions"],
        None,
        Some(64 * 1024),
        None,
    ),
    gate(
        "investigate",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "resolve_citation",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "freshness",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "knowledge_query",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "evidence_detail",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "admit_content",
        Surface::Tenant,
        Some(crate::actions::ingest_execution_receipt),
        Some("the repository the admission names"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "create_simulation",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "create_counterfactual",
        Surface::Tenant,
        Some(crate::actions::investigate),
        Some("each subject the request touches"),
        Some("investigation_api_enabled"),
        &[],
        None,
        None,
        None,
    ),
    gate(
        "mcp_tools",
        Surface::Tenant,
        None,
        None,
        None,
        &[],
        Some(
            "the JSON-RPC endpoint serves tools/list and tools/call; the decision for a call is the gate of the delegated operation, which the actions entries of those operations describe",
        ),
        None,
        None,
    ),
    // --- The health surface: served without a credential.
    gate("health_check", Surface::Public, None, None, None, &[], None, None, None),
    gate("liveness", Surface::Public, None, None, None, &[], None, None, None),
    gate("readiness", Surface::Public, None, None, None, &[], None, None, None),
];

/// One operation of the served document, read from the document itself.
#[derive(Debug)]
struct ServedOperation {
    operation_id: String,
    method: String,
    path: String,
    has_body: bool,
    request_schemas: Vec<String>,
    response_schemas: Vec<String>,
}

/// The names a schema reference carries, through the wrappers the contract
/// uses (`oneOf`, `anyOf`, arrays): the component names the document names,
/// and nothing more.
fn the_component_names(schema: &Value) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(name) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.rsplit('/').next())
    {
        names.push(name.to_string());
    }
    for key in ["oneOf", "anyOf", "items"] {
        if let Some(wrapped) = schema.get(key) {
            match wrapped {
                Value::Array(variants) => {
                    for variant in variants {
                        names.extend(the_component_names(variant));
                    }
                }
                Value::Object(_) => names.extend(the_component_names(wrapped)),
                _ => {}
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The operations of the served contract, parsed once: the identity, the
/// method, the path and the schemas are the document's own, so the actions
/// of the capabilities answer cannot drift from the contract served.
fn served_operations() -> &'static Vec<ServedOperation> {
    static OPERATIONS: OnceLock<Vec<ServedOperation>> = OnceLock::new();
    OPERATIONS.get_or_init(|| {
        let document: Value = serde_json::from_slice(SERVED_DOCUMENT)
            .expect("the served contract is valid JSON");
        let paths = document
            .get("paths")
            .and_then(Value::as_object)
            .expect("the served contract carries its paths");
        let mut operations = Vec::new();
        for (path, item) in paths {
            for method in ["get", "post", "put", "patch", "delete"] {
                let Some(operation) = item.get(method).filter(|operation| {
                    operation.get("operationId").and_then(Value::as_str).is_some()
                }) else {
                    continue;
                };
                let request_schemas = operation
                    .pointer("/requestBody/content/application/json/schema")
                    .map(the_component_names)
                    .unwrap_or_default();
                let response_schemas = ["200", "201", "202", "207"]
                    .iter()
                    .find_map(|status| {
                        operation
                            .pointer(&format!("/responses/{status}/content/application/json/schema"))
                            .map(the_component_names)
                    })
                    .unwrap_or_default();
                operations.push(ServedOperation {
                    operation_id: operation["operationId"]
                        .as_str()
                        .expect("the operationId checked above")
                        .to_string(),
                    method: method.to_ascii_uppercase(),
                    path: path.clone(),
                    has_body: operation.get("requestBody").is_some(),
                    request_schemas,
                    response_schemas,
                });
            }
        }
        operations.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.method.cmp(&right.method))
        });
        operations
    })
}

/// The resource the administrative gate decides on, derived the same way
/// the gate derives it: the method and the route with its separators and
/// its parameter braces flattened.
fn the_admin_resource(method: &str, path: &str) -> String {
    let route = path
        .strip_prefix("/api/v1/")
        .unwrap_or(path)
        .replace('/', "-")
        .replace(['{', '}'], "");
    format!("AdminApi/{}-{}", method.to_ascii_lowercase(), route)
}

/// Every operation of the served contract, with the runtime prefix on it.
///
/// `origin` is the origin the request came through, or the public base the
/// deployment declares; when neither can be resolved the href is the plain
/// path, and the caller resolves it against the prefix it used.
fn operation_actions(origin: Option<&str>, passport_body_ceiling: Option<u64>) -> Vec<OperationAction> {
    served_operations()
        .iter()
        .map(|operation| {
            let gate = GATES
                .iter()
                .find(|gate| gate.operation_id == operation.operation_id)
                .unwrap_or_else(|| {
                    panic!(
                        "the served operation {} declares no gate on the capabilities",
                        operation.operation_id
                    )
                });
            let (cedar_action, cedar_resource) = match gate.surface {
                Surface::Admin => (
                    Some(crate::actions::access_admin_api().to_string()),
                    Some(the_admin_resource(&operation.method, &operation.path)),
                ),
                Surface::Tenant => (
                    gate.cedar.map(|action| action().to_string()),
                    gate.cedar_resource.map(str::to_string),
                ),
                Surface::Public => (None, None),
            };
            let profile = match gate.surface {
                Surface::Admin => "admin",
                Surface::Tenant => "tenant",
                Surface::Public => "public",
            };
            let credential = match gate.surface {
                Surface::Public => "none",
                _ => "bearer",
            };
            let body_max_bytes = if operation.operation_id == "verify" {
                // The ceiling is the configured verifier's, never a constant
                // of the code: a deployment that pins a smaller document
                // applies a smaller ceiling, and the declaration follows it.
                // Without a verifier the operation reads no body at all.
                passport_body_ceiling
            } else if operation.has_body {
                Some(gate.body_limit_override.unwrap_or(FRAMEWORK_BODY_LIMIT))
            } else {
                None
            };
            let href = match origin {
                Some(origin) => format!("{}{}", origin.trim_end_matches('/'), operation.path),
                None => operation.path.clone(),
            };
            OperationAction {
                operation_id: operation.operation_id.clone(),
                method: operation.method.clone(),
                path: operation.path.clone(),
                href,
                profile,
                contract_version: CONTRACT_VERSION.to_string(),
                conditions: ActionConditions {
                    credential,
                    cedar_action,
                    cedar_resource,
                    config_gate: gate.config_gate,
                    deployment_features: gate.deployment_features.to_vec(),
                    note: gate.note,
                },
                schema: ActionSchemas {
                    request: operation.request_schemas.clone(),
                    response: operation.response_schemas.clone(),
                },
                limits: ActionLimits {
                    body_max_bytes,
                    page_max: gate.page_max,
                },
            }
        })
        .collect()
}

/// Pure builder for the operational capabilities snapshot.
///
/// `evidence` is what the deployment knows about **observed** conformance;
/// a deployment that says nothing (`None`, or an evidence that declares no
/// build and carries no report) gets the exact answer it always gave, with
/// no verification block anywhere. `origin` is the runtime prefix the hrefs
/// of the actions carry; without one they are plain paths.
pub(crate) fn capabilities_for_wiring(
    wiring: DeploymentWiring,
    public_base_url: Option<String>,
    evidence: Option<&ConformanceEvidence>,
    origin: Option<&str>,
    passport_body_ceiling: Option<u64>,
) -> Capabilities {
    let evidence = evidence.filter(|evidence| !evidence.is_silent());
    let formats = RepositoryFormat::served()
        .iter()
        .filter_map(|&format| {
            let operations: Vec<ModeCapability> = format
                .serves_modes()
                .iter()
                .map(|&mode| mode_capability(wiring, format, mode, evidence))
                .collect();
            let modes: Vec<&'static str> = operations
                .iter()
                .filter(|op| op.served)
                .map(|op| op.mode)
                .collect();
            (!modes.is_empty()).then_some(FormatCapability {
                name: format.as_str(),
                experimental: format.is_experimental(),
                modes,
                operations,
            })
        })
        .collect();

    let declared_formats = RepositoryFormat::declared()
        .iter()
        .map(|&format| {
            let operations: Vec<ModeCapability> = RepositoryMode::all()
                .iter()
                .map(|&mode| mode_capability(wiring, format, mode, evidence))
                .collect();
            let modes: Vec<&'static str> = operations
                .iter()
                .filter(|op| op.served)
                .map(|op| op.mode)
                .collect();
            FormatCapability {
                name: format.as_str(),
                experimental: format.is_experimental(),
                modes,
                operations,
            }
        })
        .collect();

    Capabilities {
        formats,
        declared_formats,
        profiles: deployment_profiles(wiring),
        deployment: deployment_capabilities(wiring),
        actions: operation_actions(origin, passport_body_ceiling),
        public_base_url,
    }
}

/// Build the operational capabilities snapshot for `state`.
///
/// The hrefs of the actions carry the origin the request came through when
/// it can be resolved —a trusted proxy only counts when the peer is known,
/// so the forwarded headers of an unknown peer are ignored— and fall back
/// to the declared public base, and to the plain path when nothing else is
/// decidable.
pub(crate) fn capabilities_for(state: &AppState, headers: &HeaderMap) -> Capabilities {
    let origin = state
        .public_url
        .the_origin(None, headers)
        .map(|origin| origin.as_str());
    capabilities_for_wiring(
        DeploymentWiring::from_state(state),
        state.public_url.public_base_url(),
        Some(&state.conformance_evidence),
        origin.as_deref(),
        state
            .passport_verifier
            .as_deref()
            .map(crate::handlers::passports::the_body_ceiling),
    )
}

/// `GET /api/v1/capabilities`
///
/// The formats that can be declared, what this deployment actually serves,
/// which operations are accredited with a native client, and which deployment
/// capabilities are wired.
///
/// It asks for the credential and not for a permission: it says what the
/// service can do, not what the caller may do. What the caller may do is
/// decided by Cedar, on the resource, when the caller asks for it.
#[utoipa::path(
    get,
    path = "/api/v1/capabilities",
    tag = "capabilities",
    summary = "Discover deployment capabilities",
    description = "Requires a valid Bearer credential, not a Cedar permission. Describes release-declarable formats, deployment-served modes and profiles, and conformance accreditation separately. It does not grant the caller permission on any resource or establish tenant authorization.",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The deployment capability snapshot.", body = Capabilities, content_type = "application/json"),
        (status = 401, description = "Missing or invalid credential. The plain-text body contains JSON with error unauthenticated and message unauthorized.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 503, description = "Authentication provider unavailable. The plain-text body contains JSON with error unavailable and message the capabilities are not available.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_capabilities(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Capabilities>, CapabilitiesApiError> {
    the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            crate::handlers::Authentication::Unauthorized => CapabilitiesApiError::Unauthorized,
            crate::handlers::Authentication::Unavailable => CapabilitiesApiError::Unavailable,
        })?;

    Ok(Json(capabilities_for(&state, &headers)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn full_wiring() -> DeploymentWiring {
        DeploymentWiring {
            catalog_writer: true,
            catalog_reader: true,
            catalog_search: true,
            proxy_plane: true,
            apt_snapshot_store: true,
            rpm_snapshot_store: true,
            trust_ledger: true,
            trust_plane: true,
            signed_urls: true,
            publishers: true,
            investigation: true,
            investigation_api_enabled: true,
            content_store: true,
            mcp_mirror: true,
            iam_admin: true,
        }
    }

    /// The `requires` of a profile and the `served` of that profile have
    /// to look at the same capabilities.
    ///
    /// A `requires` that says one thing and a `served` that decides with
    /// another is a contract that lies about itself: a client that reads
    /// the `requires` to know what a deployment needs would not know
    /// what it is missing.
    #[test]
    fn the_requires_of_a_profile_are_the_capabilities_that_decide_that_it_is_served() {
        let caps = capabilities_for_wiring(full_wiring(), None, None, None, None);
        let profile = caps
            .profiles
            .iter()
            .find(|profile| profile.name == "mcp-descriptor-registry")
            .expect("the profile of the descriptor registry");
        assert!(profile.served);
        assert_eq!(
            profile.requires,
            vec!["catalog_writer", "catalog_reader", "content_store"],
            "the requires are the capabilities that the served looks at"
        );
        assert!(caps.deployment.mcp_registry.available);

        // Without one of them the profile is not served, and the
        // deployment says the same thing.
        for missing in ["catalog_writer", "catalog_reader", "content_store"] {
            let wiring = DeploymentWiring {
                catalog_writer: missing != "catalog_writer",
                catalog_reader: missing != "catalog_reader",
                catalog_search: true,
                proxy_plane: true,
                apt_snapshot_store: true,
                rpm_snapshot_store: true,
                trust_ledger: true,
                trust_plane: true,
                signed_urls: true,
                publishers: true,
                investigation: true,
                investigation_api_enabled: true,
                content_store: missing != "content_store",
                mcp_mirror: true,
                iam_admin: true,
            };
            let caps = capabilities_for_wiring(wiring, None, None, None, None);
            let profile = caps
                .profiles
                .iter()
                .find(|profile| profile.name == "mcp-descriptor-registry")
                .expect("the profile of the descriptor registry");
            assert!(
                !profile.served,
                "without {missing} the profile is not served"
            );
            assert!(
                !caps.deployment.mcp_registry.available,
                "without {missing} the deployment does not serve the registry"
            );
            assert!(
                profile.unavailable_reason.is_some(),
                "without {missing} the profile says why"
            );
        }
    }

    /// The mirror of the upstream registry is a capability that a
    /// deployment **declares**: an upstream to mirror, and the catalog
    /// and the content store to keep what it mirrors.
    ///
    /// A deployment without an upstream declared does not mirror, and it
    /// says so instead of mirroring nothing and saying it did.
    #[test]
    fn the_mirror_of_the_upstream_registry_is_a_declared_capability() {
        let caps = capabilities_for_wiring(full_wiring(), None, None, None, None);
        assert!(
            caps.deployment.mcp_mirror.available,
            "a deployment that declares the upstream and has the catalog mirrors"
        );

        // Without an upstream declared there is nothing to mirror.
        let without_upstream = DeploymentWiring {
            mcp_mirror: false,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(without_upstream, None, None, None, None);
        assert!(!caps.deployment.mcp_mirror.available);
        assert_eq!(
            caps.deployment.mcp_mirror.reason,
            Some("the MCP registry mirror is not configured in this deployment")
        );

        // And without the catalog there is nowhere to keep what it mirrors.
        for missing in ["catalog_writer", "catalog_reader", "content_store"] {
            let wiring = DeploymentWiring {
                catalog_writer: missing != "catalog_writer",
                catalog_reader: missing != "catalog_reader",
                content_store: missing != "content_store",
                ..full_wiring()
            };
            let caps = capabilities_for_wiring(wiring, None, None, None, None);
            assert!(
                !caps.deployment.mcp_mirror.available,
                "without {missing} the deployment does not mirror"
            );
        }
    }

    /// Investigations are consumable only when the port is wired **and**
    /// the router mounts their routes (`investigation_api_enabled`): a
    /// deployment that wires the port but does not mount the route
    /// declares them unavailable, instead of promising a route that
    /// answers 404.
    #[test]
    fn investigations_are_available_only_when_wired_and_mounted() {
        let wired_and_mounted = DeploymentWiring {
            investigation_api_enabled: true,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(wired_and_mounted, None, None, None, None);
        assert!(caps.deployment.investigations.available);
        assert_eq!(caps.deployment.investigations.reason, None);

        let wired_not_mounted = DeploymentWiring {
            investigation_api_enabled: false,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(wired_not_mounted, None, None, None, None);
        assert!(!caps.deployment.investigations.available);
        assert_eq!(
            caps.deployment.investigations.reason,
            Some("artifact investigations are not configured in this deployment")
        );

        let mounted_not_wired = DeploymentWiring {
            investigation: false,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(mounted_not_wired, None, None, None, None);
        assert!(!caps.deployment.investigations.available);
        assert_eq!(
            caps.deployment.investigations.reason,
            Some("artifact investigations are not configured in this deployment")
        );
    }

    #[test]
    fn full_deployment_capabilities_match_registry_without_false_promises() {
        let caps = capabilities_for_wiring(
            full_wiring(),
            Some("https://artifacts.example.com".to_string()),
            None,
            None,
            None,
        );
        assert_eq!(caps.formats.len(), RepositoryFormat::served().len());
        assert_eq!(
            caps.declared_formats.len(),
            RepositoryFormat::declared().len()
        );
        assert_eq!(
            caps.public_base_url.as_deref(),
            Some("https://artifacts.example.com")
        );

        // Classic helm is offered as creatable in `formats` in its hosted,
        // proxy and group modalities, and hf is offered in its hosted and
        // proxy modalities: the client publishes the model in the hosted
        // one.
        assert!(
            caps.formats
                .iter()
                .all(|f| f.name != "hf" || f.modes == ["hosted", "proxy"])
        );
        assert!(
            caps.formats
                .iter()
                .all(|f| f.name != "helm" || f.modes == ["hosted", "proxy", "group"])
        );

        // The classic helm hosted, proxy and group cells speak the
        // helm-classic-index dialect: the group composes the same index the
        // hosted one derives and the proxy one mirrors.
        let helm = caps
            .formats
            .iter()
            .find(|f| f.name == "helm")
            .expect("helm served");
        assert_eq!(helm.modes, vec!["hosted", "proxy", "group"]);
        let helm_hosted = helm
            .operations
            .iter()
            .find(|op| op.mode == "hosted")
            .expect("helm hosted");
        assert!(helm_hosted.declarable && helm_hosted.served);
        assert_eq!(helm_hosted.dialect, "helm-classic-index");
        let helm_proxy = helm
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("helm proxy");
        assert!(helm_proxy.declarable && helm_proxy.served);
        assert_eq!(helm_proxy.dialect, "helm-classic-index");
        assert_eq!(helm_proxy.requires, vec!["proxy"]);
        let helm_group = helm
            .operations
            .iter()
            .find(|op| op.mode == "group")
            .expect("helm group");
        assert!(helm_group.declarable && helm_group.served);
        assert_eq!(helm_group.dialect, "helm-classic-index");

        // `declared_formats` still accounts for the refused modalities honestly.
        let helm_declared = caps
            .declared_formats
            .iter()
            .find(|f| f.name == "helm")
            .expect("helm declared");
        assert!(helm_declared.operations.iter().all(|op| {
            if matches!(op.mode, "hosted" | "proxy" | "group") {
                op.declarable && op.served
            } else {
                !op.declarable && !op.served && op.dialect == "helm-classic-unsupported"
            }
        }));

        // The hf hosted is offered: the client publishes the model with
        // `hf upload` and resolves it with `hf download`, and the
        // deployment needs a signing key for it.
        let hf = caps
            .formats
            .iter()
            .find(|f| f.name == "hf")
            .expect("hf served");
        assert_eq!(hf.modes, vec!["hosted", "proxy"]);
        let hf_hosted = hf
            .operations
            .iter()
            .find(|op| op.mode == "hosted")
            .expect("hf hosted operation");
        assert_eq!(hf_hosted.dialect, "hf-hub-hosted");
        assert!(hf_hosted.declarable && hf_hosted.served);
        assert_eq!(hf_hosted.requires, vec!["signed_urls"]);
        assert_eq!(hf_hosted.accreditation, "native_client");
        assert!(hf_hosted.accredited_with_native_client);

        // The hf proxy is offered: it is a modality that can be created
        // and that this deployment serves.
        let hf_proxy = hf
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("hf proxy operation");
        assert_eq!(hf_proxy.dialect, "hf-hub-proxy");
        assert!(hf_proxy.declarable && hf_proxy.served);
        assert_eq!(hf_proxy.requires, vec!["proxy"]);
        assert_eq!(hf_proxy.accreditation, "native_client");
        assert!(hf_proxy.accredited_with_native_client);

        // The group is not a modality of hf: the registry says so.
        let hf = caps
            .declared_formats
            .iter()
            .find(|f| f.name == "hf")
            .expect("hf declared");
        assert_eq!(hf.modes, vec!["hosted", "proxy"]);
        let hf_group = hf
            .operations
            .iter()
            .find(|op| op.mode == "group")
            .expect("hf group operation");
        assert!(!hf_group.declarable && !hf_group.served);
        assert_eq!(hf_group.dialect, "hf-group-unsupported");

        // Terraform distinguishes module registry (hosted) vs provider mirror (proxy).
        let terraform = caps
            .formats
            .iter()
            .find(|f| f.name == "terraform")
            .expect("terraform served");
        let tf_hosted = terraform
            .operations
            .iter()
            .find(|op| op.mode == "hosted")
            .expect("terraform hosted");
        let tf_proxy = terraform
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("terraform proxy");
        assert_eq!(tf_hosted.dialect, "terraform-module-registry");
        assert_eq!(tf_proxy.dialect, "terraform-provider-network-mirror");
        assert_eq!(tf_proxy.requires, vec!["proxy", "signed_urls"]);
        // With the signing ring configured the provider mirror is served for
        // real: the announcement matches what the handler can serve.
        assert!(caps.deployment.signed_urls.available);
        assert!(caps.deployment.signed_urls.reason.is_none());
        assert!(tf_proxy.served);
        assert!(tf_proxy.unavailable_reason.is_none());

        // HSP-593 AC2: PyPI, NuGet, Go, RPM and npm against their
        // direct proxies are accredited with their standalone native
        // clients (pip, dotnet, go, dnf, npm) by cases that already
        // existed in their suites; the wire says native_client
        // because the registry derives it from those cases, not by
        // hand.
        for (format, mode) in [
            ("pypi", "proxy"),
            ("nuget", "proxy"),
            ("go", "proxy"),
            ("rpm", "proxy"),
            ("npm", "proxy"),
        ] {
            let entry = caps
                .formats
                .iter()
                .find(|f| f.name == format)
                .expect("served format");
            let op = entry
                .operations
                .iter()
                .find(|op| op.mode == mode)
                .expect("served mode");
            assert_eq!(op.accreditation, "native_client", "{format}/{mode}");
            assert!(op.accredited_with_native_client, "{format}/{mode}");
        }

        // Maven against its direct proxy has no standalone native
        // case — the real `mvn` resolves through the group — so it
        // stays protocol-only and is never reported as native
        // accredited.
        let maven = caps
            .formats
            .iter()
            .find(|f| f.name == "maven2")
            .expect("served format");
        let maven_proxy = maven
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("served mode");
        assert_eq!(maven_proxy.accreditation, "protocol_only");
        assert!(!maven_proxy.accredited_with_native_client);

        // RPM proxy declares its rpm_snapshots requirement alongside proxy.
        assert!(caps.deployment.rpm_snapshots.available);
        let rpm = caps
            .formats
            .iter()
            .find(|f| f.name == "rpm")
            .expect("rpm served");
        let rpm_proxy = rpm
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("rpm proxy");
        assert_eq!(rpm_proxy.requires, vec!["proxy", "rpm_snapshots"]);
        let rpm_group = rpm
            .operations
            .iter()
            .find(|op| op.mode == "group")
            .expect("rpm group");
        assert!(rpm_group.requires.is_empty());
    }

    #[test]
    fn missing_deployment_dependencies_drop_modes_and_match_creation_reasons() {
        let degraded = DeploymentWiring {
            proxy_plane: false,
            apt_snapshot_store: false,
            rpm_snapshot_store: false,
            trust_ledger: false,
            signed_urls: false,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(degraded, None, None, None, None);

        assert!(!caps.deployment.proxy.available);
        assert!(!caps.deployment.apt_snapshots.available);
        assert!(!caps.deployment.rpm_snapshots.available);
        assert!(!caps.deployment.trusted_channel.available);
        assert!(!caps.deployment.promotions.available);
        assert!(!caps.deployment.signed_urls.available);

        // No format offers `proxy` in `modes`.
        for format in &caps.formats {
            assert!(
                !format.modes.contains(&"proxy"),
                "{} must not offer proxy when proxy_plane is absent",
                format.name
            );
        }

        // APT offers only `hosted`, with `proxy` and `group` explicitly marked unserved.
        let apt = caps
            .formats
            .iter()
            .find(|f| f.name == "apt")
            .expect("apt served");
        assert_eq!(apt.modes, vec!["hosted"]);
        let apt_group = apt
            .operations
            .iter()
            .find(|op| op.mode == "group")
            .expect("apt group");
        assert!(apt_group.declarable);
        assert!(!apt_group.served);
        assert_eq!(
            apt_group.unavailable_reason,
            unavailable_reason_for(degraded, RepositoryFormat::Apt, RepositoryMode::Group)
        );
        assert_eq!(
            apt_group.unavailable_reason,
            caps.deployment.apt_snapshots.reason
        );

        // Without rpm_snapshot_store (while proxy_plane is wired), only rpm/proxy
        // is excluded and reports the exact rpm_snapshots unavailability reason;
        // rpm/hosted, rpm/group, and other proxy formats stay served.
        let no_rpm_snapshots = DeploymentWiring {
            rpm_snapshot_store: false,
            ..full_wiring()
        };
        let rpm_degraded_caps = capabilities_for_wiring(no_rpm_snapshots, None, None, None, None);
        assert!(rpm_degraded_caps.deployment.proxy.available);
        assert!(!rpm_degraded_caps.deployment.rpm_snapshots.available);
        let rpm = rpm_degraded_caps
            .formats
            .iter()
            .find(|f| f.name == "rpm")
            .expect("rpm served");
        assert_eq!(rpm.modes, vec!["hosted", "group"]);
        let rpm_proxy = rpm
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("rpm proxy");
        assert!(rpm_proxy.declarable);
        assert!(!rpm_proxy.served);
        assert_eq!(rpm_proxy.requires, vec!["proxy", "rpm_snapshots"]);
        assert_eq!(
            rpm_proxy.unavailable_reason,
            unavailable_reason_for(
                no_rpm_snapshots,
                RepositoryFormat::Rpm,
                RepositoryMode::Proxy
            )
        );
        assert_eq!(
            rpm_proxy.unavailable_reason,
            rpm_degraded_caps.deployment.rpm_snapshots.reason
        );
        let rpm_group = rpm
            .operations
            .iter()
            .find(|op| op.mode == "group")
            .expect("rpm group");
        assert!(rpm_group.served);
        assert!(rpm_group.unavailable_reason.is_none());
        let npm = rpm_degraded_caps
            .formats
            .iter()
            .find(|f| f.name == "npm")
            .expect("npm served");
        assert!(npm.modes.contains(&"proxy"));

        // Without catalog_writer, no creatable formats are offered at all.
        let no_writer = DeploymentWiring {
            catalog_writer: false,
            ..full_wiring()
        };
        let empty_caps = capabilities_for_wiring(no_writer, None, None, None, None);
        assert!(empty_caps.formats.is_empty());
        assert!(!empty_caps.deployment.repository_creation.available);
        assert_eq!(
            empty_caps.deployment.repository_creation.reason,
            unavailable_reason_for(no_writer, RepositoryFormat::Raw, RepositoryMode::Hosted)
        );
    }

    #[test]
    fn missing_signing_keys_drop_terraform_proxy_and_match_the_signed_urls_reason() {
        let no_signing = DeploymentWiring {
            signed_urls: false,
            ..full_wiring()
        };
        let caps = capabilities_for_wiring(no_signing, None, None, None, None);

        assert!(!caps.deployment.signed_urls.available);
        let expected_reason = caps
            .deployment
            .signed_urls
            .reason
            .expect("the signed urls unavailability reason");

        // Without a signing key the provider mirror cannot issue archive URLs,
        // so the cell is not announced as served and the reason names `[signing]`.
        let terraform = caps
            .formats
            .iter()
            .find(|format| format.name == "terraform")
            .expect("terraform hosted remains served");
        assert_eq!(terraform.modes, vec!["hosted"]);
        let tf_proxy = terraform
            .operations
            .iter()
            .find(|op| op.mode == "proxy")
            .expect("terraform proxy operation");
        assert!(tf_proxy.declarable);
        assert!(!tf_proxy.served);
        assert_eq!(tf_proxy.requires, vec!["proxy", "signed_urls"]);
        assert_eq!(tf_proxy.unavailable_reason, Some(expected_reason));
        assert_eq!(
            tf_proxy.unavailable_reason,
            unavailable_reason_for(
                no_signing,
                RepositoryFormat::Terraform,
                RepositoryMode::Proxy
            )
        );
        let tf_hosted = terraform
            .operations
            .iter()
            .find(|op| op.mode == "hosted")
            .expect("terraform hosted operation");
        assert!(tf_hosted.served);
        assert!(tf_hosted.unavailable_reason.is_none());

        // The signing ring gates the terraform mirror alone: every other
        // proxy cell of a proxied deployment stays served.
        let npm = caps
            .formats
            .iter()
            .find(|format| format.name == "npm")
            .expect("npm served");
        assert!(npm.modes.contains(&"proxy"));
        let rpm = caps
            .formats
            .iter()
            .find(|format| format.name == "rpm")
            .expect("rpm served");
        assert!(rpm.modes.contains(&"proxy"));
    }
    /// The observation report of the tests: one build, the cases it saw.
    fn the_report(commit: &str, entries: &[Value]) -> ConformanceEvidence {
        let observations: Vec<Value> = entries.to_vec();
        let report = json!({ "commit": commit, "observations": observations });
        let parsed = hodei_catalog::parse_observation_report(&report.to_string())
            .expect("the report parses");
        ConformanceEvidence {
            deployment_commit: Some(commit.to_string()),
            report: Some(parsed),
            report_unreadable: false,
        }
    }

    fn the_entry(suite: &str, case: &str, outcome: &str, commit: &str) -> Value {
        json!({
            "suite": suite,
            "case": case,
            "outcome": outcome,
            "commit": commit,
            "client_version": "npm 10.8.1",
            "route": "/npm/npm-all/left-pad",
        })
    }

    fn the_mode_of<'a>(caps: &'a Capabilities, format: &str, mode: &str) -> &'a ModeCapability {
        caps.declared_formats
            .iter()
            .find(|entry| entry.name == format)
            .expect("the format is declared")
            .operations
            .iter()
            .find(|op| op.mode == mode)
            .expect("the operation is declared")
    }

    /// A deployment that says nothing about execution gets the exact
    /// answer it always gave: no `conformance` block anywhere, and every
    /// field that existed before is untouched.
    #[test]
    fn a_silent_deployment_changes_nothing_on_the_wire() {
        let silent = ConformanceEvidence::default();
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&silent), None, None);
        for format in &caps.declared_formats {
            for op in &format.operations {
                assert!(
                    op.conformance.is_none(),
                    "{}:{} carries a conformance block although the deployment says nothing",
                    format.name,
                    op.mode
                );
            }
        }
        // And a `None` evidence behaves the same.
        let none = capabilities_for_wiring(full_wiring(), None, None, None, None);
        for format in &none.declared_formats {
            for op in &format.operations {
                assert!(op.conformance.is_none());
            }
        }
    }

    /// A build commit without a report: every served cell is said to be
    /// unverified, with the reason that says the cases are declared and
    /// not observed. The `served` flag does not move: the verification of
    /// the evidence and the availability of the deployment are two
    /// different facts.
    #[test]
    fn a_commit_without_a_report_verifies_nothing() {
        let evidence = ConformanceEvidence {
            deployment_commit: Some("b1".to_string()),
            report: None,
            report_unreadable: false,
        };
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);
        let npm_proxy = the_mode_of(&caps, "npm", "proxy");
        let block = npm_proxy.conformance.as_ref().expect("the block exists");
        assert!(!block.verified);
        assert_eq!(block.status, "unverified");
        assert!(
            block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no conformance execution report")),
            "the reason says no report is recorded: {block:?}"
        );
        assert!(npm_proxy.served, "the unverified cell is still served");
        assert_eq!(
            block.deployment_commit.as_deref(),
            Some("b1"),
            "the block names the build it was asked about"
        );
    }

    /// Control of the foreign build: a result recorded for another build
    /// never appears as verification of this deployment, and the reason
    /// names both builds.
    #[test]
    fn a_result_of_another_build_is_never_verification() {
        let npm = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
        let case = npm.cases.first().expect("npm group declares a case");
        let evidence = the_report(
            "b1",
            &[the_entry(case.suite, case.case, "pass", "another-build")],
        );
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);
        let block = the_mode_of(&caps, "npm", "group")
            .conformance
            .as_ref()
            .expect("the block exists");
        assert!(!block.verified);
        assert_eq!(block.status, "unverified");
        assert!(
            block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("another-build") && reason.contains("b1")),
            "the reason names both builds: {block:?}"
        );
        let case_block = block
            .cases
            .iter()
            .find(|entry| entry.case == case.case)
            .expect("the case is listed");
        assert_eq!(case_block.status, "unverified");
        assert!(
            case_block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("another-build")),
            "the case says its own reason"
        );
    }

    /// Control of the envelope (revision REV-04, matiz H2): the envelope
    /// of the carried report is crossed with its own observations before
    /// anything verifies. An envelope of one build carrying the results
    /// of another is a report that contradicts itself, and a
    /// contradictory report verifies nothing — with the reason naming the
    /// two builds. A coherent report verifies exactly as before.
    #[test]
    fn an_envelope_that_disagrees_with_its_observations_verifies_nothing() {
        let npm = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
        let case = npm.cases.first().expect("npm group declares a case");

        // The mixed report: the envelope says b1, the observation says b2.
        let evidence = the_report("b1", &[the_entry(case.suite, case.case, "pass", "b2")]);
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);
        let block = the_mode_of(&caps, "npm", "group")
            .conformance
            .as_ref()
            .expect("the block exists");
        assert!(!block.verified);
        assert_eq!(block.status, "unverified");
        assert!(
            block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("envelope")
                    && reason.contains("b1")
                    && reason.contains("b2")),
            "the reason names the contradiction between the envelope and its observation: {block:?}"
        );
        let case_block = block
            .cases
            .iter()
            .find(|entry| entry.case == case.case)
            .expect("the case is listed");
        assert_eq!(case_block.status, "unverified");
        assert!(
            case_block.client_version.is_none() && case_block.route.is_none(),
            "a result the envelope never vouches for publishes no identity"
        );

        // And the coherent report of the same shape verifies as before:
        // the cross-check refuses the contradiction, not the report.
        let coherent = the_report("b1", &[the_entry(case.suite, case.case, "pass", "b1")]);
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&coherent), None, None);
        let block = the_mode_of(&caps, "npm", "group")
            .conformance
            .as_ref()
            .expect("the block exists");
        assert!(block.verified, "a coherent report verifies as before");
    }

    /// Control of the declared-but-unreadable report (matiz H3): a
    /// deployment that names a report it cannot read verifies nothing,
    /// exactly like one that records no report at all — and the reason
    /// says the report was declared and could not be read, so a broken
    /// configuration does not masquerade as a deployment that never
    /// spoke of reports. The `served` flag does not move.
    #[test]
    fn a_declared_but_unreadable_report_says_so() {
        let evidence = ConformanceEvidence {
            deployment_commit: Some("b1".to_string()),
            report: None,
            report_unreadable: true,
        };
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);
        let npm_proxy = the_mode_of(&caps, "npm", "proxy");
        let block = npm_proxy.conformance.as_ref().expect("the block exists");
        assert!(!block.verified);
        assert_eq!(block.status, "unverified");
        assert!(
            block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("cannot be read")),
            "the reason says the declared report could not be read: {block:?}"
        );
        assert!(npm_proxy.served, "the unverified cell is still served");
    }

    /// Control of the not-run: a report entry that says the case never
    /// executed verifies nothing, even on the right build.
    #[test]
    fn a_not_run_result_is_never_verification() {
        let npm = hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
        let case = npm.cases.first().expect("npm group declares a case");
        let evidence = the_report("b1", &[the_entry(case.suite, case.case, "not_run", "b1")]);
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);
        let block = the_mode_of(&caps, "npm", "group")
            .conformance
            .as_ref()
            .expect("the block exists");
        assert!(!block.verified);
        assert!(
            block
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("NOT_RUN")),
            "the not-run is said: {block:?}"
        );
    }

    /// A report of `PASS` entries on exactly this deployment's build
    /// verifies the cell, and the wire carries the client version and the
    /// route the run recorded. A case of another cell that passed does not
    /// verify anything but its own cell: the group case passing leaves the
    /// proxy cell unverified.
    #[test]
    fn a_pass_on_this_build_verifies_its_own_cell_and_no_other() {
        let npm_group =
            hodei_catalog::conformance_cell(RepositoryFormat::Npm, RepositoryMode::Group);
        let group_case = npm_group.cases.first().expect("npm group declares a case");
        let evidence = the_report(
            "b1",
            &[the_entry(group_case.suite, group_case.case, "pass", "b1")],
        );
        let caps = capabilities_for_wiring(full_wiring(), None, Some(&evidence), None, None);

        let group_block = the_mode_of(&caps, "npm", "group")
            .conformance
            .as_ref()
            .expect("the group block exists");
        assert!(group_block.verified);
        assert_eq!(group_block.status, "verified");
        assert!(group_block.reason.is_none());
        let case_block = group_block
            .cases
            .iter()
            .find(|entry| entry.case == group_case.case)
            .expect("the group case is listed");
        assert_eq!(case_block.status, "verified");
        assert_eq!(case_block.client_version.as_deref(), Some("npm 10.8.1"));
        assert_eq!(case_block.route.as_deref(), Some("/npm/npm-all/left-pad"));

        // The proxy cell has its own cases: the group case's pass is not
        // the proxy cell's proof.
        let proxy_block = the_mode_of(&caps, "npm", "proxy")
            .conformance
            .as_ref()
            .expect("the proxy block exists");
        assert!(!proxy_block.verified);
        assert_eq!(proxy_block.status, "unverified");
    }

    #[test]
    fn apm_carries_experimental_flag_and_note_while_stable_formats_omit_it() {
        let caps = capabilities_for_wiring(full_wiring(), None, None, None, None);
        let serialized = serde_json::to_value(&caps).expect("capabilities serialize");

        let apm_served = serialized["formats"]
            .as_array()
            .expect("formats array")
            .iter()
            .find(|entry| entry["name"] == "apm")
            .expect("apm is in served formats");
        assert_eq!(apm_served["experimental"], Value::Bool(true));
        let apm_hosted = apm_served["operations"]
            .as_array()
            .expect("operations array")
            .iter()
            .find(|op| op["mode"] == "hosted")
            .expect("apm hosted op");
        assert_eq!(apm_hosted["experimental"], Value::Bool(true));
        assert!(
            apm_hosted["note"]
                .as_str()
                .is_some_and(|note| note.contains("experimental")),
            "apm hosted carries an experimental note: {apm_hosted}"
        );

        let raw_served = serialized["formats"]
            .as_array()
            .expect("formats array")
            .iter()
            .find(|entry| entry["name"] == "raw")
            .expect("raw is in served formats");
        assert!(
            raw_served.get("experimental").is_none(),
            "stable formats omit experimental: {raw_served}"
        );
        let raw_hosted = raw_served["operations"]
            .as_array()
            .expect("operations array")
            .iter()
            .find(|op| op["mode"] == "hosted")
            .expect("raw hosted op");
        assert!(
            raw_hosted.get("experimental").is_none(),
            "stable operations omit experimental: {raw_hosted}"
        );
    }
}
