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

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_catalog::{RepositoryFormat, RepositoryMode, conformance_cell};

use crate::app_state::AppState;
use crate::handlers::{error_body, the_context};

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
#[derive(Debug, serde::Serialize)]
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

/// Deployment-level features that affect repository creation or user-facing workflows.
#[derive(Debug, serde::Serialize)]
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
#[derive(Debug, serde::Serialize)]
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
}

/// What a format admits.
#[derive(Debug, serde::Serialize)]
pub struct FormatCapability {
    /// The name of the format, the one that goes on the wire.
    pub name: &'static str,
    /// The modalities that **this deployment** currently serves and allows
    /// creating (preserved for backward compatibility with existing clients).
    pub modes: Vec<&'static str>,
    /// Detailed per-modality operational capabilities (dialect, declarable,
    /// served, native-client accreditation, and deployment prerequisites).
    pub operations: Vec<ModeCapability>,
}

/// What can be created and operated in this deployment.
#[derive(Debug, serde::Serialize)]
pub struct Capabilities {
    /// The formats that this deployment serves and allows creating, with their
    /// currently served modalities and operational details.
    pub formats: Vec<FormatCapability>,
    /// Complete matrix over every format in the catalog vocabulary (including
    /// declared-only formats such as `helm` and `hf` with `declarable: false`,
    /// `served: false`, and `accreditation: "not_supported"`).
    pub declared_formats: Vec<FormatCapability>,
    /// Deployment-level capabilities wired in this instance.
    pub deployment: DeploymentCapabilities,
    /// The canonical public base URL declared by the deployment, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
}

/// Pure snapshot of which optional deployment dependencies are wired in an
/// [`AppState`], shared between capability discovery and repository creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeploymentWiring {
    pub catalog_writer: bool,
    pub catalog_search: bool,
    pub proxy_plane: bool,
    pub apt_snapshot_store: bool,
    pub rpm_snapshot_store: bool,
    pub trust_ledger: bool,
    pub trust_plane: bool,
    pub signed_urls: bool,
    pub publishers: bool,
    pub investigation: bool,
}

impl DeploymentWiring {
    pub(crate) fn from_state(state: &AppState) -> Self {
        Self {
            catalog_writer: state.catalog_writer.is_some(),
            catalog_search: state.catalog_search.is_some(),
            proxy_plane: state.proxy_plane.is_some(),
            apt_snapshot_store: state.apt_snapshot_store.is_some(),
            rpm_snapshot_store: state.rpm_snapshot_store.is_some(),
            trust_ledger: state.trust_ledger.is_some(),
            trust_plane: state.trust_plane.is_some(),
            signed_urls: state.signed_urls.is_configured(),
            publishers: state.publishers.is_some(),
            investigation: state.investigation.is_some(),
        }
    }
}

/// Why `signed_urls` is unavailable, shared by the deployment feature and the
/// `(terraform, proxy)` cell so the two never drift apart.
const SIGNED_URLS_UNAVAILABLE_REASON: &str = "no signing key is configured in [signing]; terraform provider mirror archive URLs require signing keys";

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

fn required_deployment_features(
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
    requires
}

fn mode_capability(
    wiring: DeploymentWiring,
    format: RepositoryFormat,
    mode: RepositoryMode,
) -> ModeCapability {
    let cell = conformance_cell(format, mode);
    let unavailable_reason = if cell.declarable {
        unavailable_reason_for(wiring, format, mode)
    } else {
        None
    };
    let served = cell.served && unavailable_reason.is_none();
    let note = (!cell.note.is_empty()).then_some(cell.note);
    ModeCapability {
        mode: mode.as_str(),
        dialect: cell.dialect,
        declarable: cell.declarable,
        served,
        accreditation: cell.status.wire_str(),
        accredited_with_native_client: cell.status.is_native_client_accredited(),
        requires: required_deployment_features(format, mode),
        unavailable_reason,
        note,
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
            wiring.investigation,
            "artifact investigations are not configured in this deployment",
        ),
    }
}

/// Pure builder for the operational capabilities snapshot.
pub(crate) fn capabilities_for_wiring(
    wiring: DeploymentWiring,
    public_base_url: Option<String>,
) -> Capabilities {
    let formats = RepositoryFormat::served()
        .iter()
        .filter_map(|&format| {
            let operations: Vec<ModeCapability> = format
                .serves_modes()
                .iter()
                .map(|&mode| mode_capability(wiring, format, mode))
                .collect();
            let modes: Vec<&'static str> = operations
                .iter()
                .filter(|op| op.served)
                .map(|op| op.mode)
                .collect();
            (!modes.is_empty()).then_some(FormatCapability {
                name: format.as_str(),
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
                .map(|&mode| mode_capability(wiring, format, mode))
                .collect();
            let modes: Vec<&'static str> = operations
                .iter()
                .filter(|op| op.served)
                .map(|op| op.mode)
                .collect();
            FormatCapability {
                name: format.as_str(),
                modes,
                operations,
            }
        })
        .collect();

    Capabilities {
        formats,
        declared_formats,
        deployment: deployment_capabilities(wiring),
        public_base_url,
    }
}

/// Build the operational capabilities snapshot for `state`.
pub(crate) fn capabilities_for(state: &AppState) -> Capabilities {
    capabilities_for_wiring(
        DeploymentWiring::from_state(state),
        state.public_url.public_base_url(),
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

    Ok(Json(capabilities_for(&state)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_wiring() -> DeploymentWiring {
        DeploymentWiring {
            catalog_writer: true,
            catalog_search: true,
            proxy_plane: true,
            apt_snapshot_store: true,
            rpm_snapshot_store: true,
            trust_ledger: true,
            trust_plane: true,
            signed_urls: true,
            publishers: true,
            investigation: true,
        }
    }

    #[test]
    fn full_deployment_capabilities_match_registry_without_false_promises() {
        let caps = capabilities_for_wiring(
            full_wiring(),
            Some("https://artifacts.example.com".to_string()),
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

        // Neither classic helm nor hf is offered as creatable in `formats`.
        assert!(
            caps.formats
                .iter()
                .all(|f| f.name != "helm" && f.name != "hf")
        );

        // `declared_formats` still accounts for them honestly.
        let helm = caps
            .declared_formats
            .iter()
            .find(|f| f.name == "helm")
            .expect("helm declared");
        assert!(helm.modes.is_empty());
        assert!(helm.operations.iter().all(|op| {
            !op.declarable
                && !op.served
                && op.dialect == "helm-classic-unsupported"
                && op.accreditation == "not_supported"
                && !op.accredited_with_native_client
        }));

        let hf = caps
            .declared_formats
            .iter()
            .find(|f| f.name == "hf")
            .expect("hf declared");
        assert!(hf.modes.is_empty());
        assert!(hf.operations.iter().all(|op| {
            !op.declarable
                && !op.served
                && op.dialect == "hf-hub-seeded-readonly"
                && op.accreditation == "not_supported"
                && !op.accredited_with_native_client
        }));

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

        // Protocol-only cells are never reported as native-client accredited.
        for (format, mode) in [
            ("pypi", "proxy"),
            ("nuget", "proxy"),
            ("go", "proxy"),
            ("rpm", "proxy"),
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
            assert_eq!(op.accreditation, "protocol_only");
            assert!(!op.accredited_with_native_client);
        }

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
        let caps = capabilities_for_wiring(degraded, None);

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
        let rpm_degraded_caps = capabilities_for_wiring(no_rpm_snapshots, None);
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
        let empty_caps = capabilities_for_wiring(no_writer, None);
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
        let caps = capabilities_for_wiring(no_signing, None);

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
}
