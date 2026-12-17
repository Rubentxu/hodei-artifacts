//! The detail view of a package.
//!
//! The view is what the package browser shows of an asset: where the
//! bytes are, what was published, what it hangs from, what evidence there
//! is and what decision has been taken about it.
//!
//! # What the view does not say
//!
//! The trust comes from the **grant**, not from the absence of findings.
//! Content nobody has ever written about is not trusted: it is unknown,
//! and what is said about it is that it is quarantined. Confusing
//! "nobody said it is bad" with "nobody said it is good" is how a
//! registry ends up serving software without looking at it.
//!
//! And the decision that is shown is the **live** one: if the grant has
//! been revoked, the view says the content is quarantined, because that
//! is what it is now.
//!
//! # The channel of the repository
//!
//! A repository served on the `trusted` channel serves only what has a
//! live grant, and the view follows the same rule: what is not served
//! answers that it does not exist. A view that showed it would say that
//! the content exists where the download answers that it does not.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use hodei_authz::AuthorizationOutcome;
use hodei_catalog::{CatalogError, DigestScope, RepositoryFormat, TrustGrant, TrustState};
use hodei_evidence::ContentDigest;
use hodei_evidence::application::capsule::CapsuleAssembler;

use crate::app_state::AppState;
use crate::handlers::capsules::CapsuleView;
use crate::handlers::{Authentication, error_body, the_context};

/// What can fail when the detail of a package is asked for.
#[derive(Debug)]
pub enum PackageApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The principal cannot read the repository.
    Forbidden,
    /// There is nothing there, or it is not of this account.
    NotFound,
    /// The request is not coherent.
    BadRequest,
    /// The catalog or the grant ledger could not answer.
    Unavailable,
    /// What is stored cannot be read.
    Corrupt,
    /// Something failed inside.
    Internal,
}

impl IntoResponse for PackageApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Forbidden => (StatusCode::FORBIDDEN, error_body("permission", "forbidden")),
            Self::NotFound => (StatusCode::NOT_FOUND, error_body("absence", "not found")),
            Self::BadRequest => (
                StatusCode::BAD_REQUEST,
                error_body("invalid", "bad request"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "unavailable"),
            ),
            Self::Corrupt => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("corruption", "what is stored cannot be read"),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("indeterminate", "internal error"),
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

/// The detail of a package.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct PackageView {
    /// The repository.
    pub repository: String,
    /// The path of the asset inside the repository.
    pub asset_path: String,
    /// The package name.
    pub package_name: String,
    /// The package version.
    pub package_version: String,
    /// The digest of the content.
    pub digest: ContentDigest,
    /// The bytes the content has.
    pub size_bytes: u64,
    /// When it moved last.
    pub updated_at: DateTime<Utc>,
    /// The operation available to retrieve this asset.
    pub download: DownloadView,
    /// Whether this principal may ask for the promotion of this asset.
    ///
    /// A preview of the `PromoteAsset` decision on the repository: it
    /// governs how the detail presents the action and grants nothing.
    /// The promotion itself still decides, with its own evaluation.
    pub promote: PromoteView,
    /// Where the bytes are.
    pub blob: BlobView,
    /// What was published, as it was published.
    pub published: PublishedView,
    /// What it hangs from, and what hangs from it.
    pub lineage: LineageView,
    /// What the evidence says.
    pub capsule: CapsuleView,
    /// What has been decided about the content.
    pub trust: TrustView,
}

/// A protocol-specific operation, or an explicit absence of one.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DownloadView {
    /// Retrieve bytes through the indicated content surface.
    Direct {
        /// The content surface, not an arbitrary URL.
        surface: &'static str,
        /// The repository on that surface.
        repository: String,
        /// The protocol path on that surface.
        path: String,
    },
    /// No direct operation is known for this asset.
    Unavailable {
        /// A human-readable explanation.
        reason: &'static str,
    },
}

/// The promotion available to this principal, or its explicit absence.
///
/// The preview of the decision the promotion handler will take: the
/// same `PromoteAsset` evaluation on the same repository, asked here
/// only so the detail can present the action governed instead of
/// offering a button that always refuses. A preview that permits
/// grants nothing —the promotion still evaluates Cedar and the trust
/// policy— and a preview that cannot be checked does not break the
/// detail: it answers unavailable with its reason, as a blocked entry
/// of the console does.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromoteView {
    /// This principal may ask for the promotion.
    Available,
    /// No promotion may be asked for, with the reason.
    Unavailable {
        /// A human-readable explanation.
        reason: &'static str,
    },
}

/// The preview of one `PromoteAsset` evaluation.
fn promote_preview(outcome: AuthorizationOutcome) -> PromoteView {
    match outcome {
        AuthorizationOutcome::Permit => PromoteView::Available,
        AuthorizationOutcome::Deny(_) => PromoteView::Unavailable {
            reason: "Your principal may not promote assets in this repository.",
        },
        AuthorizationOutcome::Indeterminate(_) => PromoteView::Unavailable {
            reason: "Promotion permission could not be checked.",
        },
    }
}

fn download_for(format: RepositoryFormat, repository: &str, path: &str) -> DownloadView {
    let safe_path = !path.is_empty()
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    let surface = match format {
        RepositoryFormat::Raw | RepositoryFormat::Maven2 if safe_path => Some("repository"),
        RepositoryFormat::Npm
            if safe_path
                && hodei_catalog::npm::route(path).is_ok_and(|route| {
                    matches!(route, hodei_catalog::npm::Route::Tarball { .. })
                        && route.asset_path().as_deref() == Some(path)
                }) =>
        {
            Some("npm")
        }
        _ => None,
    };
    match surface {
        Some(surface) => DownloadView::Direct {
            surface,
            repository: repository.to_owned(),
            path: path.to_owned(),
        },
        None => DownloadView::Unavailable {
            reason: "Direct download is unavailable for this asset; use its native protocol client.",
        },
    }
}

/// Documentation-only mirror of the wire words of the catalog digest scope.
///
/// The runtime field is `hodei_catalog::DigestScope`, whose crate declares
/// no contract schemas; this mirror replicates its serialization exactly
/// (`global` / `account_partitioned`) so the served schema can name the
/// closed set instead of a bare string.
#[derive(Debug, Clone, Copy, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PackageDigestScope {
    /// A single blob per digest, shared by all accounts.
    Global,
    /// One blob per digest and account.
    AccountPartitioned,
}

/// Where the bytes are.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct BlobView {
    /// The digest of the content.
    pub digest: ContentDigest,
    /// The scope it lives in.
    #[schema(value_type = PackageDigestScope)]
    pub scope: DigestScope,
    /// The bytes it has.
    pub size_bytes: u64,
    /// When the reference was written.
    pub updated_at: DateTime<Utc>,
}

/// What was published.
///
/// It is the version the asset points at now: the coordinates, the digest
/// and the moment. An asset may have moved to another version after it
/// was published, and this is the version it points at.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct PublishedView {
    /// The package name.
    pub package_name: String,
    /// The package version.
    pub package_version: String,
    /// The digest of the content.
    pub digest: ContentDigest,
    /// The bytes the content has.
    pub size_bytes: u64,
    /// When it was published.
    pub published_at: DateTime<Utc>,
}

/// The line of the manifests.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct LineageView {
    /// The manifest this asset hangs from, if it hangs from one.
    pub subject: Option<ContentDigest>,
    /// The manifests that hang from this one.
    pub referrers: Vec<ReferrerView>,
}

/// A manifest that hangs from another one.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ReferrerView {
    /// The path of the referrer inside the repository.
    pub asset_path: String,
    /// The digest of the manifest.
    pub digest: ContentDigest,
    /// The bytes the manifest has.
    pub size_bytes: u64,
    /// The digest it points at.
    pub subject: ContentDigest,
}

/// Documentation-only mirror of the wire words of the catalog trust state.
///
/// The runtime field is `hodei_catalog::TrustState`, whose crate declares
/// no contract schemas; this mirror replicates its serialization exactly
/// (`quarantined` / `trusted`) so the served schema can name the closed
/// set instead of a bare string.
#[derive(Debug, Clone, Copy, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PackageTrustState {
    /// Admitted, but not promoted: in quarantine.
    Quarantined,
    /// Promoted with a trust decision in force.
    Trusted,
}

/// What has been decided about the content.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct TrustView {
    /// The trust state in this repository.
    #[schema(value_type = PackageTrustState)]
    pub state: TrustState,
    /// The decision that grants it, if there is a live one.
    pub decision: Option<DecisionView>,
}

/// The trust decision that grants a content.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct DecisionView {
    /// The decision that granted the content.
    pub decision_id: String,
    /// Who granted it.
    pub actor: String,
    /// When it was granted.
    pub granted_at: DateTime<Utc>,
}

/// `GET /api/v1/packages/{repository}/{*path}`
///
/// The path of the asset arrives with the slashes inside it, because the
/// path is what names the content inside the repository.
#[utoipa::path(
    get,
    path = "/api/v1/packages/{repository}/{path}",
    operation_id = "get_package_detail",
    tag = "packages",
    summary = "Leer el detalle JSON de un paquete del catálogo",
    description = "Devuelve solo metadatos (`PackageView`): repositorio, ruta, digest, tamaño, la acción de descarga `download`, la previsualización de promoción `promote`, dónde viven los bytes, lo publicado, el linaje, la cápsula de evidencia y la decisión de confianza viva. No sirve los bytes del artefacto: el transporte de contenido va por las superficies de contenido que la propia vista nombra en `download`, y este detalle no es una de ellas. Requiere Bearer verificado; la cuenta viene del principal verificado, nunca de la petición. Cedar decide la lectura del repositorio (acción de descarga sobre el recurso): una denegación responde 403 sin aportar dato alguno del artefacto. Un repositorio ajeno, un asset ausente y un contenido oculto por el canal confiado responden el mismo 404 indistinguible. En un repositorio del canal confiado solo se sirve lo que tiene una concesión viva; lo demás no existe para quien lee. `promote` es una previsualización de la misma evaluación `PromoteAsset` que la promoción hará: gobierna la presentación y no concede nada. La ruta del asset es un comodín terminal: conserva cada segmento y subdirectorio hasta el archivo.",
    security(("bearer_auth" = [])),
    params(
        ("repository" = String, Path, description = "Nombre del repositorio dentro de la cuenta del principal verificado."),
        ("path" = String, Path, description = "Ruta del asset dentro del repositorio, incluidos los subdirectorios: captura todos los segmentos restantes sin perder ninguno, por ejemplo `dist/app/file.tar.gz`.")
    ),
    responses(
        (status = 200, description = "El detalle JSON del paquete: metadatos, digest, acciones `download` y `promote`, blob, publicado, linaje, cápsula y confianza viva. Nunca los bytes del artefacto.", body = PackageView, content_type = "application/json"),
        (status = 400, description = "La petición al catálogo no es coherente; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar deniega leer el repositorio: la respuesta no aporta ningún dato del artefacto; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "No hay nada ahí: el asset no existe, es de otra cuenta o el canal confiado lo oculta; las tres ausencias responden igual y texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Lo almacenado no se puede leer (corrupción), el autorizador no pudo decidir o un fallo interno; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo, el libro mayor de concesiones o el almacén de evidencia no pudieron responder; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_package(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((repository, path)): Path<(String, String)>,
) -> Result<Json<PackageView>, PackageApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => PackageApiError::Unauthorized,
            Authentication::Unavailable => PackageApiError::Unavailable,
        })?;

    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(PackageApiError::Unavailable)?;
    let account = context.account().as_str();

    // The repository first: if it is not of this account, it is not
    // evaluated. A foreign repository and one that does not exist hide behind
    // the same 404, because answering differently would say it exists.
    let descriptor = reader
        .repository(account, &repository)
        .await
        .map_err(the_catalog_error)?;

    let action = crate::actions::download_asset();
    let outcome = state
        .authorize_resource
        .execute_repository(context.clone(), action.clone(), &descriptor)
        .map_err(|_| PackageApiError::Internal)?;
    match outcome {
        AuthorizationOutcome::Permit => {}
        // A denial is a decision: the principal may not read this
        // repository.
        AuthorizationOutcome::Deny(_) => return Err(PackageApiError::Forbidden),
        // An authorizer that could not decide did not say no. The view
        // does not fill the silence with a "forbidden" that would say
        // that the content exists and that the principal cannot have it.
        AuthorizationOutcome::Indeterminate(_) => return Err(PackageApiError::Internal),
    }

    // The promotion preview: the same evaluation the promotion makes,
    // asked to govern the presentation only. A refusal here does not
    // hide the detail —reading is permitted above— and an authorizer
    // that cannot answer does not break it either.
    let promote = match state.authorize_resource.execute_repository(
        context.clone(),
        crate::actions::promote_asset(),
        &descriptor,
    ) {
        Ok(outcome) => promote_preview(outcome),
        Err(_) => PromoteView::Unavailable {
            reason: "Promotion permission could not be checked.",
        },
    };

    let asset = reader
        .asset(account, &repository, &path)
        .await
        .map_err(the_catalog_error)?;
    let reference = reader
        .reference(account, &repository, &path)
        .await
        .map_err(the_catalog_error)?;
    let published = reader
        .version(account, &repository, &asset.coordinates)
        .await
        .map_err(the_catalog_error)?;
    let referrers = reader
        .referrers(account, &repository, &asset.digest)
        .await
        .map_err(the_catalog_error)?;

    // The channel of the repository decides what is served: a repository
    // served on the trusted channel serves only what has a live grant,
    // and what is not served does not exist for whoever reads. That is
    // the same gate the content surfaces go through, and the same answer:
    // a 404 for what is hidden, and a 503 when the ledger cannot say.
    crate::trust::admit(&state, account, &descriptor, &asset.digest)
        .await
        .map_err(the_admission_error)?;

    // The decision: the live grant of the ledger. What is not
    // granted is quarantined, and it is not deduced from the evidence.
    let decision = the_decision(&state, account, &repository, &asset.digest).await?;
    let state_of_trust = if decision
        .as_ref()
        .is_some_and(|grant| grant.is_active_at(Utc::now()))
    {
        TrustState::Trusted
    } else {
        TrustState::Quarantined
    };

    // The capsule: what the evidence says is there. A capsule with no
    // evidence does not say the content is bad: it says nobody
    // knows anything about it.
    let subject = crate::trust::hrn::artifact_hrn(
        descriptor.hrn.region(),
        account,
        &repository,
        &asset.digest,
    );
    let evidence = state
        .evidence_reader
        .evidence_of_subject(account, &subject)
        .await
        .map_err(|_| PackageApiError::Unavailable)?;
    let capsule = CapsuleAssembler::new().assemble(&subject, &evidence, state.identity.now());

    Ok(Json(PackageView {
        repository: repository.clone(),
        asset_path: asset.asset_path.clone(),
        package_name: asset.coordinates.package_name.clone(),
        package_version: asset.coordinates.package_version.clone(),
        digest: asset.digest.clone(),
        size_bytes: asset.size_bytes,
        updated_at: asset.updated_at,
        download: if state.content_routes_enabled {
            download_for(descriptor.format, &repository, &asset.asset_path)
        } else {
            DownloadView::Unavailable {
                reason: "The content download surface is disabled in this deployment.",
            }
        },
        promote,
        blob: BlobView {
            digest: reference.digest,
            scope: reference.scope,
            size_bytes: reference.size_bytes,
            updated_at: reference.updated_at,
        },
        published: PublishedView {
            package_name: published.coordinates.package_name,
            package_version: published.coordinates.package_version,
            digest: published.digest,
            size_bytes: published.size_bytes,
            published_at: published.published_at,
        },
        lineage: LineageView {
            subject: asset.subject.clone(),
            referrers: referrers
                .into_iter()
                .map(|referrer| ReferrerView {
                    asset_path: referrer.asset_path,
                    digest: referrer.digest,
                    size_bytes: referrer.size_bytes,
                    subject: referrer.subject,
                })
                .collect(),
        },
        capsule: CapsuleView::from(capsule),
        trust: TrustView {
            state: state_of_trust,
            decision: decision.map(DecisionView::of),
        },
    }))
}

/// The live grant of a content, if there is one.
///
/// Without a grant ledger there is no decision to read: what cannot be
/// read is not granted, and what is not granted is quarantined.
async fn the_decision(
    state: &AppState,
    account: &str,
    repository: &str,
    digest: &ContentDigest,
) -> Result<Option<TrustGrant>, PackageApiError> {
    let Some(ledger) = state.trust_ledger.as_ref() else {
        return Ok(None);
    };
    ledger
        .active_grant(account, repository, digest, Utc::now())
        .await
        .map_err(|_| PackageApiError::Unavailable)
}

/// The view of a decision.
impl DecisionView {
    fn of(grant: TrustGrant) -> Self {
        Self {
            decision_id: grant.decision_id,
            actor: grant.actor,
            granted_at: grant.granted_at,
        }
    }
}

#[cfg(test)]
mod download_tests {
    use hodei_authz::{DenyReason, IndeterminateReason};

    use super::*;

    #[test]
    fn selects_only_routes_that_serve_the_asset() {
        for format in [RepositoryFormat::Raw, RepositoryFormat::Maven2] {
            let action = serde_json::to_value(download_for(format, "libs", "a/b.jar")).unwrap();
            assert_eq!(action["surface"], "repository");
        }
        let npm = serde_json::to_value(download_for(
            RepositoryFormat::Npm,
            "libs",
            "widget/-/widget-1.0.0.tgz",
        ))
        .unwrap();
        assert_eq!(npm["surface"], "npm");
        for (format, path) in [
            (RepositoryFormat::Npm, "widget"),
            (RepositoryFormat::Oci, "blobs/sha256:abc"),
            (RepositoryFormat::Raw, "../escape"),
        ] {
            assert_eq!(
                serde_json::to_value(download_for(format, "libs", path)).unwrap()["kind"],
                "unavailable"
            );
        }
    }

    #[test]
    fn promote_preview_permits_only_on_permit() {
        let available =
            serde_json::to_value(promote_preview(AuthorizationOutcome::Permit)).unwrap();
        assert_eq!(available["kind"], "available");

        let denied = serde_json::to_value(promote_preview(AuthorizationOutcome::Deny(
            DenyReason::NoMatchingPolicy,
        )))
        .unwrap();
        assert_eq!(denied["kind"], "unavailable");
        assert!(
            denied["reason"]
                .as_str()
                .unwrap()
                .contains("may not promote assets")
        );

        let undetermined = serde_json::to_value(promote_preview(
            AuthorizationOutcome::Indeterminate(IndeterminateReason::EvaluationError),
        ))
        .unwrap();
        assert_eq!(undetermined["kind"], "unavailable");
        assert!(
            undetermined["reason"]
                .as_str()
                .unwrap()
                .contains("could not be checked")
        );
    }
}

/// The error of the catalog, translated into what the client sees.
fn the_catalog_error(error: CatalogError) -> PackageApiError {
    match error {
        CatalogError::Missing { .. } => PackageApiError::NotFound,
        CatalogError::Denied { .. } => PackageApiError::Forbidden,
        CatalogError::InvalidRequest { .. } => PackageApiError::BadRequest,
        CatalogError::Unavailable { .. } => PackageApiError::Unavailable,
        // A corrupt row is not a failure of the request: it is a failure
        // of what is stored, and it is worth telling apart from a
        // decision that could not be taken.
        CatalogError::Corrupt { .. } => PackageApiError::Corrupt,
        _ => PackageApiError::Internal,
    }
}

/// What the channel says about the content, translated into what the
/// client sees.
///
/// What is hidden answers that it does not exist: a 403 would say that
/// the content exists. What cannot be known answers that the service
/// cannot answer right now.
fn the_admission_error(admission: crate::trust::Admission) -> PackageApiError {
    match admission {
        crate::trust::Admission::Hidden => PackageApiError::NotFound,
        crate::trust::Admission::Unavailable => PackageApiError::Unavailable,
    }
}
