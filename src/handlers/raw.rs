//! The **raw** content surface: publish, download and describe.
//!
//! A raw repository stores bytes at a path. There are no packages, nor
//! versions, nor formats: there is an address and a content.
//!
//! The three requests do the same in the first three steps, and so
//! they do it in the same place:
//!
//! 1. **Authenticate.** The token goes first, always: a request without a
//!    credential is a 401 before looking at the path, the repository or
//!    anything else.
//! 2. **Read the path.** With the rules of [`crate::raw::path`], which
//!    reject traversal, double encoding, control characters
//!    and ambiguous paths.
//! 3. **Look up the repository** in the **verified** account. A
//!    repository of another account does not exist for this account, and it is
//!    answered with the same 404 as a repository that does not exist.
//!
//! And then, the Cedar decision with the corresponding action:
//! `UploadAsset` to publish, `DownloadAsset` to download. Without
//! permission there is no content, and without content it is not said that there is any.

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    AssetDisposition, CatalogError, CatalogWriter, PackageCoordinates, Publication,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, mcp,
};
use hodei_evidence::domain::content::ContentDigest;

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};
use crate::raw::{conditional, path, policy, range};

const CONTENT_TYPE: &str = "application/octet-stream";

struct UsagePreparation {
    usage: std::sync::Arc<crate::tiering::UsageObservations>,
    account: String,
    repository: String,
    digest: String,
    pending: bool,
}

impl Drop for UsagePreparation {
    fn drop(&mut self) {
        if self.pending {
            self.usage
                .update(&self.account, &self.repository, &self.digest, |entry| {
                    entry.cancelled = entry.cancelled.saturating_add(1);
                });
        }
    }
}

struct UsageTransfer {
    usage: std::sync::Arc<crate::tiering::UsageObservations>,
    account: String,
    repository: String,
    digest: String,
    origin: hodei_hub::blob::ReadOriginTracker,
    started: bool,
    finished: bool,
}

impl Drop for UsageTransfer {
    fn drop(&mut self) {
        self.usage
            .update(&self.account, &self.repository, &self.digest, |entry| {
                let counter = match self.origin.origin() {
                    hodei_hub::blob::ReadOrigin::HotCache => &mut entry.cache_hits,
                    hodei_hub::blob::ReadOrigin::Underlying => &mut entry.cache_misses,
                    hodei_hub::blob::ReadOrigin::Mixed => &mut entry.cache_mixed,
                    hodei_hub::blob::ReadOrigin::Unknown => &mut entry.cache_unknown,
                };
                *counter = counter.saturating_add(1);
            });
        if !self.finished {
            self.usage
                .update(&self.account, &self.repository, &self.digest, |entry| {
                    entry.cancelled = entry.cancelled.saturating_add(1);
                });
        }
    }
}

fn observed_body(body: Body, transfer: UsageTransfer) -> Body {
    use futures_util::StreamExt;
    let stream = body.into_data_stream();
    Body::from_stream(futures_util::stream::unfold(
        (stream, transfer),
        |(mut stream, mut transfer)| async move {
            if transfer.finished {
                return None;
            }
            if !transfer.started {
                transfer.started = true;
                transfer.usage.mark_access(
                    &transfer.account,
                    &transfer.repository,
                    &transfer.digest,
                );
                transfer.usage.update(
                    &transfer.account,
                    &transfer.repository,
                    &transfer.digest,
                    |entry| {
                        entry.started = entry.started.saturating_add(1);
                    },
                );
            }
            match stream.next().await {
                Some(Ok(bytes)) => {
                    transfer.usage.update(
                        &transfer.account,
                        &transfer.repository,
                        &transfer.digest,
                        |entry| {
                            entry.bytes_emitted =
                                entry.bytes_emitted.saturating_add(bytes.len() as u64);
                        },
                    );
                    Some((Ok::<_, axum::Error>(bytes), (stream, transfer)))
                }
                Some(Err(error)) => {
                    transfer.finished = true;
                    transfer.usage.update(
                        &transfer.account,
                        &transfer.repository,
                        &transfer.digest,
                        |entry| {
                            entry.failed = entry.failed.saturating_add(1);
                        },
                    );
                    Some((Err(error), (stream, transfer)))
                }
                None => {
                    transfer.finished = true;
                    transfer.usage.update(
                        &transfer.account,
                        &transfer.repository,
                        &transfer.digest,
                        |entry| {
                            entry.completed = entry.completed.saturating_add(1);
                        },
                    );
                    None
                }
            }
        },
    ))
}

/// The header where the client declares the content digest.
///
/// It is not mandatory: if absent, the digest is computed over what
/// arrives. If present, it is **checked**: a client that declares a digest
/// and sends something else is broken, and a server that accepts it without
/// checking is lying about what it has.
const CHECKSUM_HEADER: &str = "x-checksum-sha256";

pub use crate::resolution::ResolutionError as RawApiError;
#[allow(unused_imports)]
pub(super) use crate::resolution::{
    ProxyServed, Resolved, TheVerifiedBlocks, apply_cache_headers, apply_common_headers,
    apply_group_headers, hex_of, the_admission_error, the_admitted, the_blob_error, the_catalog,
    the_content_store, the_context, the_current_asset, the_decision, the_proxy_asset,
    the_proxy_asset_at, the_proxy_asset_verified, the_publication_error, the_repository_in,
    the_resolved_asset, the_verified_blocks_body, the_verified_body, the_verified_error,
    the_verified_reader, the_verified_window_body, write_the_content,
};

/// The requested path, with its rules.
fn the_target(uri: &OriginalUri) -> Result<path::RawTarget, RawApiError> {
    path::the_target(uri.path()).map_err(|error| RawApiError::BadRequest(error.message()))
}

/// The headers of a request, with a `Basic` credential translated to the
/// bearer token it carries.
///
/// Some installers talk to a registry through `netrc` (`curl --netrc`,
/// `mise`): they can only send `Authorization: Basic`, with the credential
/// in the **password** field. The credential itself is the same bearer
/// token the API takes everywhere else; only its transport is different.
/// This translation lives on the raw surface and nowhere else: no other
/// surface changes its contract, and the credential is **checked exactly
/// the same** — it is the same verifier, the same Cedar decision and the
/// same audit trail.
///
/// A `Basic` header that cannot be decoded, or one whose password is
/// empty, travels untouched: the authenticator answers it with a `401`,
/// as it answers any credential it does not understand. Nothing here
/// turns a broken credential into an absent one.
pub(crate) fn the_compatible_headers(headers: &HeaderMap) -> HeaderMap {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return headers.clone();
    };
    // The scheme is case-insensitive (RFC 7235): the bearer side of this
    // same header takes it that way, and so does this one.
    let Some((scheme, encoded)) = value.split_once(' ') else {
        return headers.clone();
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return headers.clone();
    }
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let Some((_, token)) = decoded.as_deref().and_then(|text| text.split_once(':')) else {
        return headers.clone();
    };
    let token = token.trim();
    if token.is_empty() {
        return headers.clone();
    }
    let mut compatible = headers.clone();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
        compatible.insert(header::AUTHORIZATION, value);
    }
    compatible
}

/// The repository, in the verified account.
///
/// The account comes from the principal: a repository of another account does not
/// exist for this one, and it is answered with the same 404 as one that
/// never existed.
async fn the_repository(
    state: &AppState,
    context: &VerifiedContext,
    repository: &str,
) -> Result<RepositoryDescriptor, RawApiError> {
    the_repository_in(
        state,
        context,
        repository,
        &[RepositoryFormat::Raw, RepositoryFormat::Maven2],
    )
    .await
}

/// The verified context of a publish request and whether it came from a
/// publisher credential.
///
/// A publisher credential that is not live is a 401; one that is valid but
/// bound to another repository (or without `upload`) is a 403. The audit
/// trail names the workload; the token and the credential never travel to it.
async fn the_publish_context(
    state: &AppState,
    headers: &HeaderMap,
    uri: &OriginalUri,
    correlation: &str,
) -> Result<(VerifiedContext, bool), RawApiError> {
    let token = crate::handlers::bearer_token(headers).ok_or(RawApiError::Unauthorized)?;
    if !crate::publishers::credential::announces_publisher(&token) {
        return Ok((the_context(state, headers).await?, false));
    }
    let service = state.publishers.as_ref().ok_or(RawApiError::Unauthorized)?;
    let gate_error = |error: crate::publishers::GateError| match error {
        crate::publishers::GateError::Invalid => RawApiError::Unauthorized,
        crate::publishers::GateError::OutsideScope => RawApiError::Forbidden,
        crate::publishers::GateError::Unavailable => RawApiError::Unavailable,
    };
    let verified = service
        .verify_credential_with_iam(&token, state.iam_admin.as_deref())
        .await
        .map_err(gate_error)?;
    let target = the_target(uri)?;
    if !verified.may_upload_to(&target.repository) {
        record_audit(
            state,
            &verified.claims.sub,
            &verified.claims.account,
            "publishers.publish",
            &target.repository,
            AuditResult::Denied,
            correlation,
        );
        return Err(gate_error(crate::publishers::GateError::OutsideScope));
    }
    let context = service.context_of(&token).await.map_err(gate_error)?;
    record_audit(
        state,
        &verified.claims.sub,
        &verified.claims.account,
        "publishers.publish",
        &target.repository,
        AuditResult::Allowed,
        correlation,
    );
    Ok((context, true))
}

/// `PUT /repository/{repository}/{*path}`
///
/// Publishes the body content at that address.
///
/// The content is written **in chunks** to the content store: a
/// one-gigabyte file does not fit in memory, and a server that
/// keeps it in memory cannot serve a one-gigabyte artifact.
///
/// And the asset and its audit event are written in the **same**
/// catalog transaction: if the event cannot be written, the asset
/// is not published. What does remain is the unreferenced blob, which is
/// reconcilable.
pub async fn publish(
    State(state): State<AppState>,
    uri: OriginalUri,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, RawApiError> {
    // The identity comes through one of two doors: the short credential of a
    // trusted publisher (OIDC exchange, HSP-152) or the user credential of
    // always. Each verifier only sees the credentials of its kind. A
    // `netrc` client brings its credential as a `Basic` password; the
    // translation above turns it into the bearer token it is.
    let correlation = correlation_id(&headers, &state.identity);
    let (context, by_publisher) = the_publish_context(
        &state,
        &the_compatible_headers(&headers),
        &uri,
        &correlation,
    )
    .await?;
    let target = the_target(&uri)?;
    // The repository of the descriptors is **reserved**. Its content is
    // the set of the descriptors that the registry of descriptors
    // composed, and the publication of the descriptors is what writes
    // there. The raw surface writes bytes at a path, and a byte that
    // nobody composed is not a descriptor: it would be a file that the
    // reading surface would have to recognize and refuse. The refusal
    // is here, at the door, and it is a 403: the repository has an
    // owner and this surface is not it.
    if target.repository == mcp::REGISTRY_REPOSITORY_KEY {
        return Err(RawApiError::ReservedNamespace(
            "the registry of the descriptors is reserved: it is written by the \
             publication of the descriptors and not by the raw surface"
                .to_string(),
        ));
    }
    // The mirror of the upstream MCP registry is **reserved** too, and for
    // the same reason: what lives there is what the synchronization
    // composed, and a client that writes bytes at a path of its own
    // choosing would be writing a document that claims to be the
    // manufacturer's. The mirror does not take the client's writes.
    if target.repository == mcp::mirror::MIRROR_REPOSITORY_KEY {
        return Err(RawApiError::ReservedNamespace(
            "the mirror of the upstream registry is reserved: it is written by the \
             synchronization of the mirror and not by the raw surface"
                .to_string(),
        ));
    }
    let repository = the_repository(&state, &context, &target.repository).await?;
    // The credential of a publisher IS its grant (the registry record an
    // administrator authorized with `ManageTrustedPublishers`), already
    // checked against this repository and `upload`; Cedar decides for users.
    if !by_publisher {
        the_decision(
            &state,
            &context,
            crate::actions::upload_asset(),
            &repository,
        )?;
    }
    // What a proxy says comes from its upstream, not from whoever asks. It goes
    // after Cedar: whoever cannot upload receives the same 403 as in
    // any other repository, and does not find out the mode.
    if !repository.mode.accepts_client_writes() {
        return Err(RawApiError::MethodNotAllowed(
            "this repository does not accept uploads",
        ));
    }
    // The maintained state of the packslip profile is **append-only**, and
    // it is append-only **by the profile**, and not by the policy of the
    // repository: the withdrawals and the sequences are what the profile
    // reads to know which versions are withdrawn and which sequence the
    // list carries, they are signed by the identity of the deployment
    // without any signature of their own, and a withdrawal that could be
    // rewritten could also be erased. The repository of the deployment
    // decides what it does with the content it holds, and the state of the
    // profile is not content of a release.
    //
    // The state lives in the repository the profile publishes in, in the
    // account the profile signs over, and the reservation is scoped to
    // that repository: a repository is resolved in the account of whoever
    // asks, so the state of the deployment is out of the reach of any
    // other account, and in no other repository of anybody is the shape
    // reserved.
    let append_only = crate::packslip::is_the_maintained_state(
        &state.packslip,
        context.account().as_str(),
        &target.repository,
        &target.asset_path,
    );

    // A Maven 2 repository decides here what is stored and what is only validated.
    let maven_file = if repository.format == RepositoryFormat::Maven2 {
        match super::maven::the_write(&repository, &target.asset_path)? {
            super::maven::Write::Absorbed(absorbed) => {
                return super::maven::absorb(
                    &state,
                    &context,
                    &repository,
                    &target.asset_path,
                    absorbed,
                    request.into_body(),
                    &correlation,
                )
                .await;
            }
            super::maven::Write::File { file, replace } => Some((file, replace)),
        }
    } else {
        None
    };
    let current =
        the_current_asset(&state, &context, &target.repository, &target.asset_path).await?;
    // A frozen repository refuses before a byte is read or written (HSP-322).
    if let Err(refusal) = crate::publish_freeze::gate(
        &state,
        &context,
        &repository,
        &target.asset_path,
        current.is_some(),
        &correlation,
    ) {
        return Err(match refusal {
            crate::publish_freeze::Refusal::Frozen => {
                RawApiError::Conflict(crate::publish_freeze::REFUSED_REASON)
            }
            crate::publish_freeze::Refusal::Unavailable => RawApiError::Unavailable,
        });
    }
    let current_etag = current
        .as_ref()
        .map(|asset| conditional::the_etag(&asset.digest));
    let current_digest = current.as_ref().map(|asset| asset.digest.clone());

    // The condition is checked **before** writing the bytes: a
    // request that is not going to be carried out leaves no bytes in the store.
    let outcome = conditional::the_write_condition(
        conditional::the_if_match(&headers).as_deref(),
        conditional::the_if_none_match(&headers).as_deref(),
        current_etag.as_deref(),
    );
    if matches!(outcome, conditional::WriteOutcome::Failed) {
        return Err(RawApiError::PreconditionFailed);
    }

    // If the address publishes once, publishing other content is a
    // conflict. And this is said **before** reading the body when the client
    // has declared the digest: a client that already knows it cannot
    // publish has no reason to send the content.
    // In Maven the replacement is decided by the file's version, not by `raw.replace`.
    let replace = match &maven_file {
        Some((_, replace)) => *replace,
        // The maintained state of the profile is append-only, and the
        // policy of the repository does not say otherwise: a repository
        // that allows the replacement of its content does not get to
        // rewrite the state of the profile.
        None if append_only => policy::ReplacePolicy::Deny,
        None => policy::the_replace_policy(&repository.config.config_settings),
    };
    let declared = declared_digest(&headers)?;
    if replace == policy::ReplacePolicy::Deny
        && let Some(current) = current_digest.as_ref()
        && let Some(declared) = declared.as_ref()
        && declared != current
    {
        if append_only {
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "packslip.maintained_state.refused",
                &format!("{}/{}", target.repository, target.asset_path),
                AuditResult::Denied,
                &correlation,
            );
            return Err(RawApiError::Conflict(crate::packslip::APPEND_ONLY_REASON));
        }
        return Err(RawApiError::Conflict(
            "the path already holds another content",
        ));
    }

    // When the address publishes once, the incoming content must
    // be **the same** as what is already there. If it is not, the write is
    // aborted and not a single byte is left in the store.
    let refuse_replacement = match (replace, current_digest.as_ref()) {
        (policy::ReplacePolicy::Deny, Some(current)) => Some(current),
        _ => None,
    };
    let body = match &maven_file {
        Some((file, _)) => super::maven::the_file_body(file, request.into_body()).await?,
        None => request.into_body(),
    };
    let (digest, length) = write_the_content(
        &state,
        context.account().as_str(),
        body,
        declared,
        refuse_replacement,
    )
    .await
    .map_err(|error| match error {
        // The state of the profile is not rewritten, and the refusal says
        // why: the reason is not the policy of the repository.
        RawApiError::Conflict(_) if append_only => {
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "packslip.maintained_state.refused",
                &format!("{}/{}", target.repository, target.asset_path),
                AuditResult::Denied,
                &correlation,
            );
            RawApiError::Conflict(crate::packslip::APPEND_ONLY_REASON)
        }
        error => error,
    })?;

    // Admission (HSP-153): a repository that declares it decides the digest
    // **before** the catalog is written. A refusal returns here, so nothing is
    // published; the unreferenced blob is the GC's, never served.
    if let Err(refusal) =
        crate::admission::gate(&state, context.account().as_str(), &repository, &digest).await
    {
        record_audit(
            &state,
            context.principal().subject().as_str(),
            context.account().as_str(),
            "admission.refused",
            &format!("{}/{}", target.repository, digest),
            AuditResult::Denied,
            &correlation,
        );
        return Err(refusal);
    }

    let publication = Publication {
        repository: target.repository.clone(),
        asset_path: target.asset_path.clone(),
        // The version of raw content is the **content**: a
        // published version does not change, and if the content changes, it is another
        // version. The path is the package name, because in a
        // raw repository the path is what names the content.
        coordinates: PackageCoordinates {
            package_name: target.asset_path.clone(),
            package_version: digest.value.clone(),
        },
        digest: digest.clone(),
        size_bytes: length,
        tags: Vec::new(),
        actor: context.principal().subject().as_str().to_string(),
        correlation_id: correlation.clone(),
        // Replacement is decided by the **repository**, not the client: an
        // address publishes once unless the repository's configuration
        // says it can be replaced. What is not rewritten
        // is the previous version, which is still there.
        overwrite: replace == policy::ReplacePolicy::Allow,
        // The client's condition travels to the catalog, which checks it
        // **inside** the transaction that writes. The check
        // above is a courtesy: it says early what is going to happen, but the
        // one that counts is the catalog's, because there is no window there between
        // checking and writing.
        precondition: conditional::the_precondition(
            conditional::the_if_match(&headers).as_deref(),
            conditional::the_if_none_match(&headers).as_deref(),
        ),
        // Raw content hangs from nothing: the `subject` is a
        // relation of OCI manifests, and here there is no manifest.
        subject: None,
    };

    let (_, writer) = the_catalog(&state)?;
    let outcome = writer
        .publish(context.account().as_str(), publication)
        .await
        .map_err(|error| the_publication_error(&error))?;

    let etag = conditional::the_etag(&outcome.reference.digest);
    // The status is stated by the **catalog**, not by a read made before
    // writing: what is there now is the truth, and an earlier read
    // may be stale. The body says the same, and does not contradict
    // itself.
    let (status, created, replaced) = match outcome.disposition {
        AssetDisposition::Created => (StatusCode::CREATED, true, false),
        AssetDisposition::Replaced => (StatusCode::OK, false, true),
        AssetDisposition::Unchanged => (StatusCode::OK, false, false),
    };
    let body = serde_json::json!({
        "repository": target.repository,
        "path": target.asset_path,
        "digest": outcome.reference.digest.to_string(),
        "size_bytes": outcome.reference.size_bytes,
        "etag": etag,
        "created": created,
        "replaced": replaced,
    });
    let mut response = (status, axum::Json(body)).into_response();
    apply_common_headers(&mut response, &etag, &correlation);
    // The `Location` is a **URI reference**: the path that was just
    // published, as it can be written in a URI. The admitted segments
    // are those of RFC 3986, so the reference is valid without
    // encoding anything.
    if let Ok(location) = HeaderValue::from_str(&format!(
        "/repository/{}/{}",
        target.repository, target.asset_path
    )) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(response)
}

/// What the provenance read asks for.
#[derive(Debug, serde::Deserialize)]
pub struct ProvenanceQuery {
    /// The repository key.
    pub repository: String,
    /// The path of the content.
    pub path: String,
}

/// `GET /api/v1/provenance?repository=&path=`
///
/// The provenance receipts of a proxy path, the most recent
/// first. It is authorized by the same action as reading the content
/// (`DownloadAsset`): whoever can download it can know where it came from.
///
/// The response carries no credentials or queries: the receipt already
/// excludes them when written.
#[utoipa::path(
    get,
    path = "/api/v1/provenance",
    tag = "provenance",
    params(
        ("repository" = String, Query, description = "La clave del repositorio proxy."),
        ("path" = String, Query, description = "La ruta del contenido dentro del repositorio."),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Los recibos de procedencia que el canal de confianza admite para esa ruta, del más reciente al más antiguo: upstream de origen, url fuente, versión de configuración, digest, tamaño, checksum, resultado, actor y momento de la obtención. Los digests que el canal ya no admite no se nombran, como si no existieran.", body = Object, content_type = "application/json"),
        (status = 400, description = "Falta el parámetro repository o path, o la ruta no pasa las reglas de validación del contenido; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega `DownloadAsset` sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta, no es servible en esta entrega o la ruta no tiene recibos que el canal admita; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El autorizador no pudo decidir o un registro de procedencia está corrupto; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este servicio no guarda registro de procedencia; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo, el registro de procedencia o el canal de confianza no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn provenance(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<ProvenanceQuery>,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let headers = the_compatible_headers(&headers);
    let context = the_context(&state, &headers).await?;
    // The path is validated with the same rules as the content's.
    let target = path::the_target(&format!("/repository/{}/{}", query.repository, query.path))
        .map_err(|error| RawApiError::BadRequest(error.message()))?;
    let repository = the_repository(&state, &context, &target.repository).await?;
    the_decision(
        &state,
        &context,
        crate::actions::download_asset(),
        &repository,
    )?;
    let plane = state
        .proxy_plane
        .as_ref()
        .ok_or(RawApiError::NotImplemented(
            "this service keeps no provenance ledger",
        ))?;
    let receipts = plane
        .ledger
        .receipts_of(
            context.account().as_str(),
            &target.repository,
            &target.asset_path,
        )
        .await
        .map_err(|error| the_publication_error(&error))?;
    // A receipt speaks of a digest: if the channel does not let that digest be served,
    // it does not say it exists either. It is the same gate as the read.
    let mut admitted = Vec::with_capacity(receipts.len());
    for receipt in receipts {
        match crate::trust::admit(
            &state,
            context.account().as_str(),
            &repository,
            &receipt.digest,
        )
        .await
        {
            Ok(_) => admitted.push(receipt),
            Err(crate::trust::Admission::Hidden) => {}
            Err(other) => return Err(the_admission_error(other)),
        }
    }
    let receipts: Vec<serde_json::Value> = admitted
        .iter()
        .map(|receipt| {
            serde_json::json!({
                "id": receipt.id,
                "repository": receipt.repository,
                "path": receipt.asset_path,
                "upstream": receipt.upstream_id,
                "source_url": receipt.source_url,
                "config_version": receipt.config_version,
                "digest": receipt.digest.to_string(),
                "size_bytes": receipt.size_bytes,
                "checksum": receipt.checksum,
                "status": receipt.status,
                "redirects": receipt.redirects,
                "etag": receipt.etag,
                "last_modified": receipt.last_modified,
                "outcome": receipt.outcome.as_str(),
                "actor": receipt.actor,
                "correlation_id": receipt.correlation_id,
                "fetched_at": receipt.fetched_at,
            })
        })
        .collect();
    Ok(axum::Json(serde_json::json!({ "receipts": receipts })).into_response())
}

/// How many released digests the answer of a deletion lists; the rest is only
/// counted (`released_total`).
const MAX_RELEASED_LISTED: usize = 100;

/// The answer of a refusal that names its own code.
fn refusal(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({"error": code, "message": message})),
    )
        .into_response()
}

/// `DELETE /repository/{repository}/{*path}` (HSP-113)
///
/// Deletes the asset at that address and the history of its path. It is a
/// **logical** deletion: the catalog stops naming the content and the blob is
/// left for the garbage collector, which keeps whatever another reference or a
/// hold still names. No byte is deleted here.
///
/// # Retention
///
/// A **digest** hold protects its own bytes through the collector. A
/// **repository** or **account** hold (a legal hold) is a promise about
/// everything that scope references, and it is resolved from the references the
/// catalog holds: deleting the rows would make the promise vacuous. So a
/// deletion is refused with `409 E_DELETE_HELD` while an active hold of the
/// repository or of the account is in force, and nothing is removed. The check
/// reads the holds just before the write; a hold placed in the instant between
/// the two is not seen (a window, not a guarantee), and the collector's own
/// per-digest holds remain the last line.
///
/// # Order and answers
///
/// Authenticate, read the path, look up the repository in the verified account
/// (another account's repository is the same 404 as one that never existed),
/// the dedicated Cedar action `DeleteAsset` (403, audited), the retention check
/// (409). Past the gates, deleting what is not there answers `200` with
/// `deleted: false`. A deletion that removed something is said in the audit
/// trail as it happened: the event is written with the removal in the same
/// catalog transaction, and the diagnostic sink records `Allowed`, or `Conflict`
/// when the answer is not a clean success (`409 E_DELETE_PARTIAL` more versions
/// than one call removes, repeat it; `409 E_DELETE_UNSETTLED` the path was
/// published again while deleting, or the verification could not be read).
pub async fn delete(
    State(state): State<AppState>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let headers = the_compatible_headers(&headers);
    let context = the_context(&state, &headers).await?;
    let target = the_target(&uri)?;
    // The registry of the descriptors is reserved, and it is reserved
    // for writing **and** for deleting: a descriptor that is published
    // is published for good, and the registry does not delete. The
    // refusal is the same one the publication gets.
    if target.repository == mcp::REGISTRY_REPOSITORY_KEY {
        return Err(RawApiError::ReservedNamespace(
            "the registry of the descriptors is reserved: it is written by the \
             publication of the descriptors and not by the raw surface"
                .to_string(),
        ));
    }
    // The mirror of the upstream MCP registry is reserved for deleting too:
    // a mirrored descriptor is what the synchronization composed, and the
    // client does not delete it. The refusal is the same one the
    // synchronization gets.
    if target.repository == mcp::mirror::MIRROR_REPOSITORY_KEY {
        return Err(RawApiError::ReservedNamespace(
            "the mirror of the upstream registry is reserved: it is written by the \
             synchronization of the mirror and not by the raw surface"
                .to_string(),
        ));
    }
    let repository = the_repository(&state, &context, &target.repository).await?;
    let action = crate::actions::delete_asset();
    let resource = format!("{}/{}", target.repository, target.asset_path);
    let audit = |resource: &str, result: AuditResult| {
        record_audit(
            &state,
            context.principal().subject().as_str(),
            context.account().as_str(),
            &action.to_string(),
            resource,
            result,
            &correlation,
        );
    };
    if let Err(error) = the_decision(&state, &context, action.clone(), &repository) {
        audit(
            &resource,
            if matches!(error, RawApiError::Forbidden) {
                AuditResult::Denied
            } else {
                AuditResult::Failed
            },
        );
        return Err(error);
    }
    // Only a raw repository: the other formats derive protocol metadata from
    // what they publish (manifests, packuments, indexes) and need a deletion
    // that knows that format; this one never guesses.
    if repository.format != RepositoryFormat::Raw || !repository.mode.accepts_client_writes() {
        audit(&resource, AuditResult::Failed);
        return Err(RawApiError::MethodNotAllowed(
            "deleting is served for hosted raw repositories only",
        ));
    }
    // The maintained state of the packslip profile is **append-only**: a
    // withdrawal that could be deleted would put the release back in the
    // signed list as an active one, and a sequence that could be deleted
    // would make the list go back. The refusal is explicit: it is not a
    // deletion that cannot be found, it is a deletion that is not served.
    //
    // The state lives in the repository the profile publishes in, in the
    // account the profile signs over: the reservation is scoped to that
    // repository, and a deletion of anything else is a deletion of the
    // content of whoever asks.
    if crate::packslip::is_the_maintained_state(
        &state.packslip,
        context.account().as_str(),
        &target.repository,
        &target.asset_path,
    ) {
        audit(&resource, AuditResult::Denied);
        return Err(RawApiError::MethodNotAllowed(
            "the maintained state of the packslip profile is append-only: a withdrawal and a \
             sequence cannot be deleted",
        ));
    }
    // A frozen repository refuses a deletion as it refuses a publication
    // (HSP-322): removing a path changes what the repository serves.
    if let Err(refusal) = crate::publish_freeze::gate(
        &state,
        &context,
        &repository,
        &target.asset_path,
        true,
        &correlation,
    ) {
        return Err(match refusal {
            crate::publish_freeze::Refusal::Frozen => {
                RawApiError::Conflict(crate::publish_freeze::REFUSED_REASON)
            }
            crate::publish_freeze::Refusal::Unavailable => RawApiError::Unavailable,
        });
    }
    // Retention first. Without the collector's service the holds cannot be
    // read, and a deletion that cannot check them is not offered.
    let Some(gc) = state.gc.as_ref() else {
        audit(&resource, AuditResult::Failed);
        return Err(RawApiError::NotImplemented(
            "deleting needs the garbage collection service to check the retention holds",
        ));
    };
    let account = context.account().as_str();
    let held = match gc.holds().await {
        Ok(holds) => {
            let now = chrono::Utc::now();
            holds.iter().any(|hold| {
                hold.is_active(now)
                    && match &hold.scope {
                        hodei_catalog::HoldScope::Repository {
                            account: held_account,
                            repository: held_repository,
                        } => held_account == account && *held_repository == target.repository,
                        hodei_catalog::HoldScope::Account {
                            account: held_account,
                        } => held_account == account,
                        hodei_catalog::HoldScope::Digest { .. } => false,
                    }
            })
        }
        Err(_) => {
            audit(&resource, AuditResult::Failed);
            return Err(RawApiError::Unavailable);
        }
    };
    if held {
        audit(&resource, AuditResult::Denied);
        return Ok(refusal(
            StatusCode::CONFLICT,
            "E_DELETE_HELD",
            "an active retention hold of the repository or of the account is in force: nothing was deleted",
        ));
    }
    let (_, writer) = match the_catalog(&state) {
        Ok(pair) => pair,
        Err(error) => {
            audit(&resource, AuditResult::Failed);
            return Err(error);
        }
    };
    let deletion = match writer
        .delete_asset(
            account,
            &target.repository,
            &target.asset_path,
            context.principal().subject().as_str(),
            &correlation,
        )
        .await
    {
        Ok(deletion) => deletion,
        Err(error) => {
            // The write is one guarded transaction: an error here means it did
            // not commit, or that nothing can be said about it; either way no
            // removal is claimed.
            audit(&resource, AuditResult::Failed);
            return Err(the_publication_error(&error));
        }
    };
    // What is said is what happened: the counts travel in the resource.
    let said = format!(
        "{resource} versions={} released={}",
        deletion.versions_removed,
        deletion.released.len()
    );
    if deletion.removed {
        audit(
            &said,
            if deletion.settled {
                AuditResult::Allowed
            } else {
                AuditResult::Conflict
            },
        );
    }
    let released_total = deletion.released.len();
    let body = serde_json::json!({
        "repository": target.repository,
        "path": target.asset_path,
        "deleted": deletion.removed,
        "versions_removed": deletion.versions_removed,
        "released_total": released_total,
        "released": deletion
            .released
            .iter()
            .take(MAX_RELEASED_LISTED)
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
    });
    if deletion.partial {
        let mut body = body;
        body["error"] = "E_DELETE_PARTIAL".into();
        body["message"] =
            "more versions than one deletion removes remain: repeat the request".into();
        return Ok((StatusCode::CONFLICT, axum::Json(body)).into_response());
    }
    if !deletion.settled {
        let mut body = body;
        body["error"] = "E_DELETE_UNSETTLED".into();
        body["message"] = "the path was published again while it was deleted, or the check afterwards could not be read: look at the path before assuming it is empty".into();
        return Ok((StatusCode::CONFLICT, axum::Json(body)).into_response());
    }
    Ok(axum::Json(body).into_response())
}

/// `GET /repository/{repository}/{*path}`
///
/// Returns the content at that address.
///
/// Supports `Range` and the `If-Match` and `If-None-Match` conditions, per
/// RFC 9110. And it says it supports ranges with `Accept-Ranges`, which is what
/// a client reads to know whether it can request a chunk.
pub async fn download(
    State(state): State<AppState>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let (response, _) = the_content(state, uri, headers, false).await?;
    Ok(response)
}

/// `HEAD /repository/{repository}/{*path}`
///
/// The same as `GET`, without the body. The headers are the same, and
/// `Content-Length` is that of the response the `GET` would have given: that
/// of the whole content, or that of the chunk when the request asks for a
/// chunk. A `HEAD` that states one length and then a `GET` states another
/// is a server that does not know what it has.
pub async fn describe(
    State(state): State<AppState>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let (response, _) = the_content(state, uri, headers, true).await?;
    Ok(response)
}

/// The content of an address, with its conditions and its range.
///
/// The `head` parameter says whether the response carries the body: `HEAD` brings
/// the same headers and no bytes.
async fn the_content(
    state: AppState,
    uri: OriginalUri,
    headers: HeaderMap,
    head: bool,
) -> Result<(Response, String), RawApiError> {
    // A `netrc` client cannot name a scheme: its `Basic` password is the
    // bearer token, and it is checked as one.
    let headers = the_compatible_headers(&headers);
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    // The trail says what happened, **also** when what happened is that
    // it could not be served: a log that does not say who tried to read and
    // was rejected is a log with a hole.
    let resource = match the_target(&uri) {
        Ok(target) => format!("{}/{}", target.repository, target.asset_path),
        // A path that cannot be read has no name: the one that
        // arrived is stated, which is what the client sent.
        Err(_) => uri.path().to_string(),
    };
    let outcome = the_content_of(&state, &context, &uri, &headers, head, &correlation).await;
    let result = match &outcome {
        Ok(_) => AuditResult::Allowed,
        Err(RawApiError::Forbidden) => AuditResult::Denied,
        Err(_) => AuditResult::Failed,
    };
    record_audit(
        &state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "download",
        &resource,
        result,
        &correlation,
    );
    outcome
}

/// The content, once it is known who requests it.
async fn the_content_of(
    state: &AppState,
    context: &VerifiedContext,
    uri: &OriginalUri,
    headers: &HeaderMap,
    head: bool,
    correlation: &str,
) -> Result<(Response, String), RawApiError> {
    let target = the_target(uri)?;
    // The mirror of the upstream MCP registry is **reserved for reading
    // too**, and for a stronger reason than the write: what lives there is
    // what the synchronization composed, and the mirror serves it only
    // through its own surface, which applies the approval, hides what the
    // upstream retired and expires the stale copies. The raw surface knows
    // none of that: a byte read here would be a descriptor that nobody
    // approved, served through a side door that bypasses the revision. The
    // only reading of the mirror is the mirror's.
    if target.repository == mcp::mirror::MIRROR_REPOSITORY_KEY {
        return Err(RawApiError::ReservedNamespace(
            "the mirror of the upstream registry is reserved: it is read through \
             the surface of the mirror, which applies the approval, and not \
             through the raw surface"
                .to_string(),
        ));
    }
    let repository = the_repository(state, context, &target.repository).await?;
    the_decision(
        state,
        context,
        crate::actions::download_asset(),
        &repository,
    )?;

    let correlation = correlation.to_string();
    // In Maven, metadata and checksums are not stored in a hosted one: they are derived
    // from what is published. A group composes them from what its members contribute
    // (the union of versions, the checksum of the file that wins). A proxy
    // serves those of the upstream as is, like any other content. The
    // rest of the paths follow the normal flow.
    if repository.format == RepositoryFormat::Maven2 {
        let derived = match repository.mode {
            RepositoryMode::Hosted => {
                super::maven::the_derived(
                    state,
                    context,
                    &repository,
                    &target.asset_path,
                    headers,
                    head,
                    &correlation,
                )
                .await?
            }
            RepositoryMode::Group => {
                super::maven::the_group_derived(
                    state,
                    context,
                    &repository,
                    &target.asset_path,
                    headers,
                    head,
                    &correlation,
                )
                .await?
            }
            _ => None,
        };
        if let Some(response) = derived {
            return Ok((response, correlation));
        }
    }
    // Aqua's curated manifest is projected only for hosted Raw. Proxy and
    // Group retain their ordinary asset resolution and are not certified here.
    if let Some(response) = the_aqua_registry(
        state,
        context,
        &repository,
        &target.asset_path,
        headers,
        head,
        &correlation,
    )
    .await?
    {
        return Ok((response, correlation));
    }
    // The version list a `mise` installer discovers releases through is
    // **derived** from what is committed, not kept: it cannot name a
    // version whose files were never published.
    if let Some(response) = the_mise_version_list(
        state,
        context,
        &repository,
        &target.asset_path,
        headers,
        head,
        &correlation,
    )
    .await?
    {
        return Ok((response, correlation));
    }
    let Resolved {
        asset,
        served,
        resolved_by,
        repository,
    } = the_resolved_asset(state, context, repository, &target.asset_path, &correlation).await?;

    // The trust gate: Cedar already said this person can
    // read the repository; it remains to say whether this **digest** may be served
    // through its channel. It goes before the read conditions: a 304 or a
    // 412 would say the content exists.
    crate::trust::admit(
        state,
        context.account().as_str(),
        &repository,
        &asset.digest,
    )
    .await
    .map_err(the_admission_error)?;

    let usage_account = context.account().as_str().to_owned();
    let usage_repository = target.repository.clone();
    let usage_digest = asset.digest.to_string();
    state
        .usage
        .update(&usage_account, &usage_repository, &usage_digest, |entry| {
            entry.authorized = entry.authorized.saturating_add(1);
        });
    let mut preparation = UsagePreparation {
        usage: state.usage.clone(),
        account: usage_account.clone(),
        repository: usage_repository.clone(),
        digest: usage_digest.clone(),
        pending: true,
    };
    let outcome: Result<(Response, String), RawApiError> = async {
        let etag = conditional::the_etag(&asset.digest);
        let outcome = conditional::the_read_condition(
            conditional::the_if_match(headers).as_deref(),
            conditional::the_if_none_match(headers).as_deref(),
            Some(&etag),
        );
        match outcome {
            conditional::ReadOutcome::Failed => return Err(RawApiError::PreconditionFailed),
            conditional::ReadOutcome::NotModified => {
                if head {
                    state
                        .usage
                        .mark_access(&usage_account, &usage_repository, &usage_digest);
                    state
                        .usage
                        .update(&usage_account, &usage_repository, &usage_digest, |entry| {
                            entry.heads = entry.heads.saturating_add(1);
                        });
                }
                // The client already has this content: 304, with the tag
                // so that it knows which one it has.
                let mut response = StatusCode::NOT_MODIFIED.into_response();
                apply_common_headers(&mut response, &etag, &correlation);
                apply_cache_headers(&mut response, &served);
                apply_group_headers(&mut response, &resolved_by);
                return Ok((response, correlation));
            }
            conditional::ReadOutcome::Serve => {}
        }

        let length = asset.size_bytes;
        let request = match range::the_range(
            headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok()),
            length,
        ) {
            Ok(request) => request,
            Err(range::RangeError::Unsatisfiable) => {
                return Err(RawApiError::RangeNotSatisfiable(length));
            }
        };

        // The transfer is the common verified reader (HSP-405): every byte
        // on the wire comes from **what was verified** -- the verdict's own
        // buffer on the small route, bounded chunks of the verified spool on
        // the large one. A handler that read the source again would serve
        // what nobody verified, and would hold memory proportional to what
        // the client asked for; neither happens here.
        let reader = the_verified_reader(state)?;

        // The per-fragment route: when the deployment opted in and the
        // content's evidence is registered in its authority, the content is
        // served from its VERIFIED BLOCKS -- one block at a time, with no
        // spool at all. A content without evidence keeps the strict route
        // below (which refuses it when it does not fit the declared spool
        // ceiling), and evidence that does not check is a refusal: doubt
        // never serves.
        let manifest = if head {
            crate::manifest_route::TheRoute::NotApplicable
        } else {
            crate::manifest_route::the_route(state, &asset.digest, length).await?
        };

        // `HEAD` brings no body, but it brings **the same headers** that
        // `GET` would bring: the length it states is that of the response, which
        // with a chunk is the chunk's, and not that of the whole content. A
        // `HEAD` that says `Content-Length: 100` and a `GET` that returns ten
        // bytes are two servers that do not know each other.
        let mut usage_origin = hodei_hub::blob::ReadOriginTracker::default();
        let (body, status, content_range, response_length) = match request {
            range::RangeRequest::Whole => {
                if head {
                    (Body::empty(), StatusCode::OK, None, length)
                } else {
                    match manifest {
                        crate::manifest_route::TheRoute::Source(source) => {
                            let blocks = source
                                .the_whole()
                                .await
                                .map_err(crate::manifest_route::the_refusal)?;
                            usage_origin = blocks.origin_tracker();
                            (
                                the_verified_blocks_body(TheVerifiedBlocks::Whole(blocks)),
                                StatusCode::OK,
                                None,
                                length,
                            )
                        }
                        crate::manifest_route::TheRoute::NotApplicable => {
                            let (content, origin) = reader
                                .the_whole_observed(&asset.digest, Some(length))
                                .await
                                .map_err(|error| the_verified_error(&error))?;
                            usage_origin.observe(origin);
                            let served = content.the_length();
                            (the_verified_body(content), StatusCode::OK, None, served)
                        }
                    }
                }
            }
            range::RangeRequest::Single { first, last } => {
                let served = last - first + 1;
                let content_range = range::the_content_range(first, last, length);
                if head {
                    (
                        Body::empty(),
                        StatusCode::PARTIAL_CONTENT,
                        Some(content_range),
                        served,
                    )
                } else {
                    match manifest {
                        crate::manifest_route::TheRoute::Source(source) => {
                            let blocks = source
                                .the_window(first, served)
                                .await
                                .map_err(crate::manifest_route::the_refusal)?;
                            usage_origin = blocks.origin_tracker();
                            (
                                the_verified_blocks_body(TheVerifiedBlocks::Window(blocks)),
                                StatusCode::PARTIAL_CONTENT,
                                Some(content_range),
                                served,
                            )
                        }
                        crate::manifest_route::TheRoute::NotApplicable => {
                            let (content, origin) = reader
                                .the_whole_observed(&asset.digest, Some(length))
                                .await
                                .map_err(|error| the_verified_error(&error))?;
                            usage_origin.observe(origin);
                            (
                                the_verified_window_body(content, Some((first, served))),
                                StatusCode::PARTIAL_CONTENT,
                                Some(content_range),
                                served,
                            )
                        }
                    }
                }
            }
        };

        if head {
            state
                .usage
                .mark_access(&usage_account, &usage_repository, &usage_digest);
        }
        state
            .usage
            .update(&usage_account, &usage_repository, &usage_digest, |entry| {
                if head {
                    entry.heads = entry.heads.saturating_add(1);
                }
                if matches!(request, range::RangeRequest::Single { .. }) {
                    entry.ranges = entry.ranges.saturating_add(1);
                }
            });
        let body = if head {
            body
        } else {
            observed_body(
                body,
                UsageTransfer {
                    usage: state.usage.clone(),
                    account: usage_account,
                    repository: usage_repository,
                    digest: usage_digest,
                    origin: usage_origin,
                    started: false,
                    finished: false,
                },
            )
        };
        let mut response = (status, body).into_response();
        apply_common_headers(&mut response, &etag, &correlation);
        apply_cache_headers(&mut response, &served);
        apply_group_headers(&mut response, &resolved_by);
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
        response
            .headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        // The content is binary and is not rendered: this is stated, so that the
        // browser does not make it up.
        response.headers_mut().insert(
            header::HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
        if let Some(content_range) = content_range
            && let Ok(value) = HeaderValue::from_str(&content_range)
        {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        // The verified length is known before the first byte is served: the
        // response declares it on the wire as before. A `HEAD` says how much
        // the response brings, and the response brings nothing; a `GET` of a
        // streaming body would otherwise be answered chunked, which would be
        // a change of the contract the clients already read.
        if let Ok(value) = HeaderValue::from_str(&response_length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
        Ok((response, correlation))
    }
    .await;
    preparation.pending = false;
    if outcome.is_err() {
        state.usage.update(
            &preparation.account,
            &preparation.repository,
            &preparation.digest,
            |entry| {
                entry.failed = entry.failed.saturating_add(1);
            },
        );
    }
    outcome
}

/// The digest the client declares, if it declares one.
///
/// A header that is not a digest is a **malformed** header, not an
/// absent one: the client has said something, and what it said makes no
/// sense. Accepting it silently would be accepting a promise that cannot
/// be checked.
fn declared_digest(headers: &HeaderMap) -> Result<Option<ContentDigest>, RawApiError> {
    let Some(value) = headers.get(CHECKSUM_HEADER) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| RawApiError::BadRequest("the declared digest is not valid"))?
        .trim();
    // The algorithm name is case-insensitive: `SHA256:` says the
    // same as `sha256:`. A prefix that is not that of this algorithm is
    // a promise that cannot be checked.
    let value = match value.split_once(':') {
        Some((algorithm, value)) if algorithm.eq_ignore_ascii_case("sha256") => value,
        Some(_) => {
            return Err(RawApiError::BadRequest(
                "the declared digest is not a sha256",
            ));
        }
        None => value,
    };
    let digest = ContentDigest::sha256(value);
    if !digest.is_well_formed() {
        return Err(RawApiError::BadRequest(
            "the declared digest is not a valid sha256",
        ));
    }
    Ok(Some(digest))
}

// ---------------------------------------------------------------------------
// The version list of an internal binary release (`mise` http backend)
// ---------------------------------------------------------------------------

/// The file that names the versions of a released tool.
///
/// The convention of a release: `{tool-directory}/versions.txt`. An
/// installer (`mise` and its `http` backend) reads that list to discover
/// the versions it can install.
const MISE_VERSION_LIST_FILE: &str = "versions.txt";

/// The Aqua manifest is bounded because projection reads and parses it in memory.
const AQUA_MANIFEST_MAX_BYTES: u64 = 1024 * 1024;

/// The placeholder a recipe uses to name the version it installs.
const AQUA_VERSION_PLACEHOLDER: &str = "{{.Version}}";

/// The stand-in used while a template is read, so that the placeholder is
/// never mistaken for a version that exists.
const AQUA_VERSION_TOKEN: &str = "HODEI_AQUA_VERSION_TOKEN";

/// Why an Aqua recipe is not projected.
///
/// The reasons are told apart so that a refusal can be read: a registry that
/// is not served says `404`, and the reason lives in the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AquaRejection {
    /// A field holds a shape that the client does not read there.
    UnexpectedShape,
    /// The recipe carries a key that the allowlist does not admit.
    UnknownKey(String),
    /// A URL cannot be read.
    MalformedUrl,
    /// The recipe does not name a package.
    MissingName,
    /// A node of the recipe does not carry the key its shape requires.
    MissingKey(String),
    /// The name is empty, or carries segments a path cannot hold.
    InvalidName,
    /// Another recipe of the same manifest already has this name.
    DuplicateName,
    /// The recipe is not an HTTP one.
    UnsupportedType,
    /// The recipe carries a GitHub identity, which would ask GitHub for versions.
    GitHubIdentity,
    /// The recipe does not name the artefact it installs.
    MissingArchiveUrl,
    /// The artefact URL does not name the version it installs.
    MissingVersionPlaceholder,
    /// The artefact URL does not point to this deployment.
    ExternalOrigin,
    /// The URL carries a credential, a query or a fragment.
    ForbiddenUrlShape,
    /// The URL names another repository.
    ForeignRepository,
    /// The URL does not name a release of this package.
    ForeignPackagePath,
    /// The recipe does not declare a checksum.
    MissingChecksum,
    /// The checksum is not a SHA-256 served over HTTP.
    UnsupportedChecksum,
    /// The checksum does not name the sidecar it verifies.
    MissingChecksumUrl,
    /// The sidecar is not the sidecar of the artefact.
    SidecarMismatch,
}

// ---------------------------------------------------------------------------
// The allowlist of a curated recipe
// ---------------------------------------------------------------------------

/// The keys a curated recipe may carry.
///
/// The list is an **allowlist**, and it is one on purpose. A denylist would
/// have to name every key the client could use to leave this deployment, and
/// that list grows with the client: the key that motivated this rule,
/// `github_artifact_attestations`, makes `mise` verify the attestations of
/// the artefact against `api.github.com`, and nothing about the name says
/// so. An allowlist only has to know what **is** allowed, and it is closed
/// by construction: a key that the client learns to read tomorrow is refused
/// today, without anybody having to notice it.
///
/// The keys are the ones `mise` 2026.8.6 reads for a `type: http` recipe
/// (`crates/aqua-registry/src/types.rs`, `AquaPackage`) and that cannot make
/// the client contact anybody else. The keys that **would** be not here:
/// `repo_owner` and `repo_name` (the GitHub identity of the package),
/// `version_source` (where the versions are read from), `cosign`,
/// `slsa_provenance`, `minisign` and `github_artifact_attestations` (the
/// verification of the artefact against a third party). They are refused at
/// **every** level of the recipe, and not only here.
///
/// Two keys that the client **does** read are refused all the same, and the
/// reason is the profile, and not the client: `overrides` and
/// `version_overrides` carry a package of their own, with its own `url` and
/// its own `checksum`. The projection only rewrites the `url` and the
/// sidecar of the recipe of the first level, and so the `url` of an override
/// would be checked by origin alone —scheme, host and port— and not by
/// repository, nor by package: an override could point to another
/// repository of the same deployment, and it would be served without the
/// sidecar check and without the release check that the recipe of the first
/// level goes through. In this profile —`type: http`, an explicit `url` and
/// a pinned version— they bring nothing and open a hole.
const AQUA_RECIPE_KEYS: &[&str] = &[
    "type",
    "name",
    "description",
    "url",
    "files",
    "supported_envs",
    "format",
    "version_constraint",
    "version_prefix",
    "version_filter",
    "rosetta2",
    "windows_arm_emulation",
    "complete_windows_ext",
    "no_asset",
    "error_message",
    "vars",
    "replacements",
    "format_overrides",
    "checksum",
    "asset",
    "path",
    "private",
    "append_ext",
    "windows_ext",
    // The other names a package answers to (`RegistryPackageRow::aliases`).
    // They are names, and not places to fetch from.
    "aliases",
];

/// The keys a checksum may carry (`AquaChecksum`).
///
/// `url` and `asset` are read: the URL is the sidecar the projection
/// rewrites, and the asset names the file the checksum applies to. The keys
/// that would make the client verify a signature against a third party
/// (`cosign`, `minisign`, `github_artifact_attestations`) are not here.
const AQUA_CHECKSUM_KEYS: &[&str] = &[
    "type",
    "algorithm",
    "pattern",
    "file_format",
    "enabled",
    "replacements",
    "url",
    "asset",
];

/// The keys a checksum pattern may carry (`AquaChecksumPattern`).
const AQUA_PATTERN_KEYS: &[&str] = &["checksum", "file"];

/// The keys a file may carry (`AquaFile`).
///
/// `link` names the path the file is linked at, **inside** the tree the
/// artefact is extracted to (`types/file.rs`): it is a path of the
/// installation, and not a place to fetch from.
const AQUA_FILE_KEYS: &[&str] = &["name", "src", "link", "hard"];

/// The keys a variable may carry (`AquaVar`).
const AQUA_VAR_KEYS: &[&str] = &["name", "default", "required"];

/// The keys a format override may carry (`AquaFormatOverride`).
const AQUA_FORMAT_OVERRIDE_KEYS: &[&str] = &["goos", "format"];

/// The shape of a node of a curated recipe.
#[derive(Debug, Clone, Copy)]
enum AquaShape {
    /// A recipe (`AquaPackage`).
    Recipe,
    /// A checksum (`AquaChecksum`).
    Checksum,
    /// A checksum pattern (`AquaChecksumPattern`).
    Pattern,
    /// A file (`AquaFile`).
    File,
    /// A variable (`AquaVar`).
    Var,
    /// A format override (`AquaFormatOverride`).
    FormatOverride,
}

impl AquaShape {
    /// The keys this shape admits.
    fn allowed_keys(self) -> &'static [&'static str] {
        match self {
            Self::Recipe => AQUA_RECIPE_KEYS,
            Self::Checksum => AQUA_CHECKSUM_KEYS,
            Self::Pattern => AQUA_PATTERN_KEYS,
            Self::File => AQUA_FILE_KEYS,
            Self::Var => AQUA_VAR_KEYS,
            Self::FormatOverride => AQUA_FORMAT_OVERRIDE_KEYS,
        }
    }

    /// The keys this shape **requires**.
    ///
    /// The client parses the whole registry, and not recipe by recipe: a
    /// node that does not carry the key its struct requires does not parse,
    /// and the catalogue is then useless for the consumer, recipe by recipe
    /// or not. The keys are the ones that the structs of the client declare
    /// without a default (`crates/aqua-registry/src/types.rs`): `name` in a
    /// file and in a variable, `checksum` in a pattern of a checksum, and
    /// `goos` and `format` in a format override.
    ///
    /// `AquaPackage` carries a `#[serde(default)]` at the level of the
    /// struct, so no key of a recipe is required, and neither is any key of
    /// a checksum.
    fn required_keys(self) -> &'static [&'static str] {
        match self {
            Self::Recipe | Self::Checksum => &[],
            Self::Pattern => &["checksum"],
            Self::File | Self::Var => &["name"],
            Self::FormatOverride => &["goos", "format"],
        }
    }
}

/// Validates the keys of a node of a curated recipe, and the shape of what
/// they hold.
///
/// The walk is **recursive**, and it is recursive on purpose: a key that is
/// allowed at the top of a recipe can carry a map of its own, and that map
/// is walked too, with the keys its own shape admits. A recipe that hides a
/// URL three levels deep, or a verification against a third party inside the
/// replacements of its checksum, does not get past here.
///
/// The walk also checks the keys that a shape **requires**: the client parses
/// the whole registry, and a node that lacks a key its struct declares
/// without a default would make the catalogue useless for the consumer.
///
/// The origin compared here is the one the deployment declares, and it is
/// compared for **every** string of the recipe that names a place.
fn the_aqua_fields(
    mapping: &serde_yaml::Mapping,
    shape: AquaShape,
    origin: &url::Url,
) -> Result<(), AquaRejection> {
    for (key, value) in mapping {
        let Some(key) = key.as_str() else {
            return Err(AquaRejection::UnknownKey(String::from(
                "<a key that is not text>",
            )));
        };
        if !shape.allowed_keys().contains(&key) {
            return Err(AquaRejection::UnknownKey(key.to_string()));
        }
        the_aqua_field(key, value, shape, origin)?;
    }
    // The keys the shape **requires** are checked once the node has been
    // walked: a node that does not carry them does not parse for the
    // client, and the whole registry is then useless.
    for required in shape.required_keys() {
        if !mapping.contains_key(serde_yaml::Value::String((*required).to_string())) {
            return Err(AquaRejection::MissingKey((*required).to_string()));
        }
    }
    Ok(())
}

/// Validates what one key of a node holds.
///
/// The shape of the value depends on the key and on the shape of the node:
/// the same `url` is a text in a recipe and a map in nothing, and the same
/// `replacements` is a map of texts in a recipe and in a checksum.
fn the_aqua_field(
    key: &str,
    value: &serde_yaml::Value,
    shape: AquaShape,
    origin: &url::Url,
) -> Result<(), AquaRejection> {
    match shape {
        AquaShape::Recipe => match key {
            "files" => the_aqua_list(value, AquaShape::File, origin),
            "vars" => the_aqua_list(value, AquaShape::Var, origin),
            "format_overrides" => the_aqua_list(value, AquaShape::FormatOverride, origin),
            "replacements" => the_aqua_free_map(value, origin),
            "checksum" => the_aqua_map(value, AquaShape::Checksum, origin),
            "aliases" => the_aqua_aliases(value, origin),
            _ => the_aqua_scalar(value, origin),
        },
        AquaShape::Checksum => match key {
            "pattern" => the_aqua_map(value, AquaShape::Pattern, origin),
            "replacements" => the_aqua_free_map(value, origin),
            _ => the_aqua_scalar(value, origin),
        },
        _ => the_aqua_scalar(value, origin),
    }
}

/// Validates a node of a shape that is a map.
fn the_aqua_map(
    value: &serde_yaml::Value,
    shape: AquaShape,
    origin: &url::Url,
) -> Result<(), AquaRejection> {
    let mapping = value.as_mapping().ok_or(AquaRejection::UnexpectedShape)?;
    the_aqua_fields(mapping, shape, origin)
}

/// Validates a node of a shape that is a list of nodes.
fn the_aqua_list(
    value: &serde_yaml::Value,
    shape: AquaShape,
    origin: &url::Url,
) -> Result<(), AquaRejection> {
    let list = value.as_sequence().ok_or(AquaRejection::UnexpectedShape)?;
    for item in list {
        the_aqua_map(item, shape, origin)?;
    }
    Ok(())
}

/// Validates a map whose keys are **data** and not schema.
///
/// The replacements of a recipe name what the client rewrites in the names
/// of the files of the artefact. The keys are data, so they are not weighed
/// against a list; the values are texts, and they are weighed like any
/// other text of the recipe.
fn the_aqua_free_map(value: &serde_yaml::Value, origin: &url::Url) -> Result<(), AquaRejection> {
    let mapping = value.as_mapping().ok_or(AquaRejection::UnexpectedShape)?;
    for (_, item) in mapping {
        the_aqua_scalar(item, origin)?;
    }
    Ok(())
}

/// Validates the other names a package answers to.
///
/// The client reads a list of names, and it may read a list of entries that
/// name one. Nothing else is read there.
fn the_aqua_aliases(value: &serde_yaml::Value, origin: &url::Url) -> Result<(), AquaRejection> {
    let list = value.as_sequence().ok_or(AquaRejection::UnexpectedShape)?;
    for item in list {
        // The client reads an alias as a map with a `name`
        // (`registry_alias_name`: `alias.get("name")?.as_str()`) and ignores
        // anything else. An alias that is not a name is refused here, so
        // that a curator does not declare an alias that does not exist
        // without being told.
        let serde_yaml::Value::Mapping(mapping) = item else {
            return Err(AquaRejection::UnexpectedShape);
        };
        for (key, value) in mapping {
            if key.as_str() != Some("name") {
                return Err(AquaRejection::UnknownKey(String::from(
                    "<an alias that is not a name>",
                )));
            }
            let serde_yaml::Value::String(name) = value else {
                return Err(AquaRejection::UnexpectedShape);
            };
            if name.contains("://") {
                the_aqua_contained(name, origin)?;
            }
        }
    }
    Ok(())
}

/// Validates a text, and the URL it may carry.
///
/// Every string of the recipe that names a place is checked: a string that
/// carries a scheme is a URL, and it has to be **this** deployment.
fn the_aqua_scalar(value: &serde_yaml::Value, origin: &url::Url) -> Result<(), AquaRejection> {
    match value {
        serde_yaml::Value::String(text) => {
            if text.contains("://") {
                the_aqua_contained(text, origin)?;
            }
            Ok(())
        }
        serde_yaml::Value::Bool(_) | serde_yaml::Value::Number(_) | serde_yaml::Value::Null => {
            Ok(())
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                the_aqua_scalar(item, origin)?;
            }
            Ok(())
        }
        _ => Err(AquaRejection::UnexpectedShape),
    }
}

/// Checks that a URL names **this** deployment, and nothing else.
///
/// The comparison is by scheme, host and effective port: `https://host` and
/// `https://host:443` are the same place, and `https://host:8443` is
/// another one. A URL that carries a credential, a query or a fragment is
/// refused: the first would put a secret in a place that is written in
/// logs, and the others would make the served URL say something the
/// projection does not know.
fn the_aqua_contained(text: &str, origin: &url::Url) -> Result<(), AquaRejection> {
    let parsed = url::Url::parse(&text.replace(AQUA_VERSION_PLACEHOLDER, AQUA_VERSION_TOKEN))
        .map_err(|_| AquaRejection::MalformedUrl)?;
    if parsed.scheme() != origin.scheme()
        || parsed.host_str() != origin.host_str()
        || the_effective_port(&parsed) != the_effective_port(origin)
    {
        return Err(AquaRejection::ExternalOrigin);
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AquaRejection::ForbiddenUrlShape);
    }
    Ok(())
}

/// The validated shape of an Aqua recipe.
///
/// The templates keep the version placeholder: the version is chosen when the
/// tool is installed, not when the manifest is projected.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AquaRecipe {
    /// The name of the package.
    name: String,
    /// The path of the artefact, relative to `mise/{name}/`.
    archive_template: String,
    /// The path of the sidecar, relative to `mise/{name}/`.
    checksum_template: String,
    /// The name of the artefact inside its version directory.
    archive_pattern: String,
}

/// The port a URL addresses, with the default of its scheme.
///
/// A URL that does not name a port addresses the default of its scheme, and
/// a URL that names it addresses that one: `https://host` and
/// `https://host:443` are the same place, and comparing them as different
/// ones would refuse a recipe that points to the very deployment that serves
/// it.
fn the_effective_port(url: &url::Url) -> Option<u16> {
    url.port().or_else(|| match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    })
}

/// The value of a key of a mapping, when it is a string.
fn the_text<'a>(mapping: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    mapping
        .get(serde_yaml::Value::String(key.to_string()))
        .and_then(serde_yaml::Value::as_str)
}

/// The name of a package, when it is one that a path can hold.
///
/// The name of a package in Aqua is an **identity**, and not only a label:
/// `owner/repo` is how the client names a package that is not a tool of its
/// own, and the client warns —the `invalid aqua tool` notice— when the name
/// has no `/` in it. The name is therefore read as **segments**, separated
/// by `/`, and every segment has to hold a name that a path can hold:
///
/// - no segment is empty —`owner//repo`, `/owner` and `owner/` are refused—;
/// - no segment walks up —`.` and `..` are refused, and with them every
///   form of traversal;
/// - inside a segment, only letters, digits, `-`, `_` and `.` are admitted.
///
/// A name of a single word is still a name, and it is still admitted: the
/// compatibility with what has already been published comes first.
///
/// The traversal is impossible **because** the name is validated here and
/// because the URL that is served is rebuilt from the segments that were
/// validated. Nothing of what the name says reaches the client unchecked.
fn the_aqua_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        if !segment.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
        }) {
            return None;
        }
    }
    Some(name.to_string())
}

/// Validates one Aqua recipe and returns the templates it may be projected with.
///
/// The validation is **pure**: it decides from the recipe, the public origin
/// of the deployment and the repository it is served from, and it never looks
/// at the catalog. What is published decides later, and only about the
/// versions that exist.
///
/// The origin compared here is the one the deployment declares. A recipe that
/// points anywhere else — another host, another repository, another package —
/// is refused, and so is one that would make the installer ask GitHub.
///
/// The **identity** of the recipe comes first: the name is read before
/// anything else, because everything that follows —the prefix of the URL, the
/// path of the release, the path that is served— is built on it, and a name
/// that a path cannot hold cannot be the base of any of them.
///
/// Then the **allowlist**: a recipe that carries a key the client could use
/// to leave this deployment is refused before any of it is read, and the
/// refusal names the key.
fn the_aqua_recipe(
    recipe: &serde_yaml::Mapping,
    origin: &str,
    repository: &str,
    seen: &mut std::collections::BTreeSet<String>,
) -> Result<AquaRecipe, AquaRejection> {
    let base = url::Url::parse(origin).map_err(|_| AquaRejection::ExternalOrigin)?;
    if recipe.contains_key(serde_yaml::Value::String("repo_owner".into()))
        || recipe.contains_key(serde_yaml::Value::String("repo_name".into()))
    {
        return Err(AquaRejection::GitHubIdentity);
    }
    let name = the_text(recipe, "name").ok_or(AquaRejection::MissingName)?;
    let name = the_aqua_name(name).ok_or(AquaRejection::InvalidName)?;
    the_aqua_fields(recipe, AquaShape::Recipe, &base)?;

    if the_text(recipe, "type") != Some("http") {
        return Err(AquaRejection::UnsupportedType);
    }
    if seen.contains(&name) {
        return Err(AquaRejection::DuplicateName);
    }

    let url_template = the_text(recipe, "url").ok_or(AquaRejection::MissingArchiveUrl)?;
    if !url_template.contains(AQUA_VERSION_PLACEHOLDER) {
        return Err(AquaRejection::MissingVersionPlaceholder);
    }
    let parsed =
        url::Url::parse(&url_template.replace(AQUA_VERSION_PLACEHOLDER, AQUA_VERSION_TOKEN))
            .map_err(|_| AquaRejection::MissingArchiveUrl)?;
    if parsed.scheme() != base.scheme()
        || parsed.host_str() != base.host_str()
        || the_effective_port(&parsed) != the_effective_port(&base)
    {
        return Err(AquaRejection::ExternalOrigin);
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AquaRejection::ForbiddenUrlShape);
    }
    let url_prefix = format!("/repository/{repository}/mise/{name}/");
    let archive_rest = parsed
        .path()
        .strip_prefix(&url_prefix)
        .ok_or(AquaRejection::ForeignRepository)?;
    let archive_rest = archive_rest
        .strip_prefix(&format!("{AQUA_VERSION_TOKEN}/"))
        .ok_or(AquaRejection::ForeignPackagePath)?;
    // There is no `..` to look for in the rest of the path: `url::Url::parse`
    // normalizes the segments of a path, so a URL that walks up names
    // another place, and the prefix above refuses it. The URL that is
    // served is **rebuilt** as well — origin, repository, package and the
    // segments that were checked here — so nothing of what was published
    // reaches the client except what was validated.

    let checksum = recipe
        .get(serde_yaml::Value::String("checksum".into()))
        .and_then(serde_yaml::Value::as_mapping)
        .ok_or(AquaRejection::MissingChecksum)?;
    if the_text(checksum, "type") != Some("http")
        || the_text(checksum, "algorithm") != Some("sha256")
    {
        return Err(AquaRejection::UnsupportedChecksum);
    }
    let checksum_url = the_text(checksum, "url").ok_or(AquaRejection::MissingChecksumUrl)?;
    if !checksum_url.contains(AQUA_VERSION_PLACEHOLDER) {
        return Err(AquaRejection::MissingVersionPlaceholder);
    }
    let checksum_parsed =
        url::Url::parse(&checksum_url.replace(AQUA_VERSION_PLACEHOLDER, AQUA_VERSION_TOKEN))
            .map_err(|_| AquaRejection::MissingChecksumUrl)?;
    if checksum_parsed.scheme() != base.scheme()
        || checksum_parsed.host_str() != base.host_str()
        || the_effective_port(&checksum_parsed) != the_effective_port(&base)
    {
        return Err(AquaRejection::ExternalOrigin);
    }
    if !checksum_parsed.username().is_empty()
        || checksum_parsed.password().is_some()
        || checksum_parsed.query().is_some()
        || checksum_parsed.fragment().is_some()
    {
        return Err(AquaRejection::ForbiddenUrlShape);
    }
    let checksum_rest = checksum_parsed
        .path()
        .strip_prefix(&url_prefix)
        .ok_or(AquaRejection::ForeignRepository)?;
    // The sidecar is the sidecar of **this** artefact: the same path with the
    // `.sha256` suffix, and nothing else.
    let expected_rest = format!("{AQUA_VERSION_TOKEN}/{archive_rest}.sha256");
    if checksum_rest != expected_rest {
        return Err(AquaRejection::SidecarMismatch);
    }

    let recipe = AquaRecipe {
        name,
        archive_template: format!("{AQUA_VERSION_PLACEHOLDER}/{archive_rest}")
            .replace(AQUA_VERSION_TOKEN, AQUA_VERSION_PLACEHOLDER),
        checksum_template: format!(
            "{AQUA_VERSION_PLACEHOLDER}/{}.sha256",
            archive_rest.replace(AQUA_VERSION_TOKEN, AQUA_VERSION_PLACEHOLDER)
        ),
        archive_pattern: archive_rest.replace(AQUA_VERSION_TOKEN, AQUA_VERSION_PLACEHOLDER),
    };
    // The name is taken only when the recipe is accepted: a refused recipe
    // does not reserve a name that a valid one could use.
    seen.insert(recipe.name.clone());
    Ok(recipe)
}

/// Projects the curated Aqua registry to releases that exist and pass Raw trust.
async fn the_aqua_registry(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    headers: &HeaderMap,
    head: bool,
    correlation: &str,
) -> Result<Option<Response>, RawApiError> {
    if repository.format != RepositoryFormat::Raw
        || repository.mode != RepositoryMode::Hosted
        || asset_path != "aqua/registry.yaml"
    {
        return Ok(None);
    }
    let manifest = the_current_asset(state, context, &repository.repo_key, asset_path)
        .await?
        .ok_or(RawApiError::NotFound)?;
    if manifest.size_bytes > AQUA_MANIFEST_MAX_BYTES {
        return Err(RawApiError::NotFound);
    }
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &manifest.digest,
    )
    .await
    .map_err(the_admission_error)?;
    let store = the_content_store(state)?;
    let bytes = store
        .get(&manifest.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let mut document: serde_yaml::Value =
        serde_yaml::from_slice(&bytes).map_err(|_| RawApiError::NotFound)?;
    // The packages are **taken out** of the document, and the document is
    // not the one that is served: what travels to the client is a **new**
    // document with a single key, `packages`. The other keys of the first
    // level of the published manifest are not read by the client, and they
    // are not in the allowlist either, so they do not travel.
    let packages = document
        .get_mut("packages")
        .and_then(serde_yaml::Value::as_sequence_mut)
        .map(std::mem::take)
        .ok_or(RawApiError::NotFound)?;
    let origin = state
        .public_url
        .public_base_url()
        .ok_or(RawApiError::NotFound)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut projected = Vec::new();
    for mut recipe in packages {
        let Some(mapping) = recipe.as_mapping() else {
            return Err(RawApiError::NotFound);
        };
        let validated = match the_aqua_recipe(mapping, &origin, &repository.repo_key, &mut seen) {
            Ok(validated) => validated,
            Err(rejection) => {
                tracing::warn!(
                    target: "hodei_artifacts::raw",
                    repository = %repository.repo_key,
                    ?rejection,
                    "an Aqua recipe is not projected: the curated manifest is refused"
                );
                return Err(RawApiError::NotFound);
            }
        };
        let name = validated.name.as_str();
        let (reader, _) = the_catalog(state)?;
        let assets = match reader
            .assets_under(
                context.account().as_str(),
                &repository.repo_key,
                &format!("mise/{name}/"),
            )
            .await
        {
            Ok(assets) => assets,
            Err(CatalogError::Denied { .. }) => return Err(RawApiError::Forbidden),
            // `InvalidRequest` is what the catalog answers when the prefix
            // holds more assets than it is willing to list: the Dgraph
            // implementation of `assets_under` refuses a prefix that is over
            // `MAX_ASSETS_UNDER` (20 000), and it says so with a request
            // that is not valid. Every other failure of the call is a
            // failure of the transport, and it is `Unavailable`, and not
            // this.
            //
            // That refusal is about the **prefix**, and not about the
            // deployment: this recipe is unavailable, and the rest of the
            // catalog keeps being served. A package with tens of thousands
            // of releases does not take the whole manifest down with it.
            Err(error @ CatalogError::InvalidRequest { .. }) => {
                tracing::warn!(
                    target: "hodei_artifacts::raw",
                    repository = %repository.repo_key,
                    package = %name,
                    ?error,
                    "an Aqua recipe is not projected: the catalog does not list its releases"
                );
                continue;
            }
            Err(_) => return Err(RawApiError::Unavailable),
        };
        let mut available = false;
        for asset in &assets {
            let Some(rest) = asset.asset_path.strip_prefix(&format!("mise/{name}/")) else {
                continue;
            };
            let Some((version, file)) = rest.split_once('/') else {
                continue;
            };
            let expected_archive = validated
                .archive_pattern
                .replace(AQUA_VERSION_PLACEHOLDER, version);
            if version.is_empty() || file != expected_archive {
                continue;
            }
            let sidecar_path = format!("mise/{name}/{version}/{expected_archive}.sha256");
            let Some(sidecar) = assets
                .iter()
                .find(|candidate| candidate.asset_path == sidecar_path)
            else {
                continue;
            };
            let archive_admitted =
                crate::trust::admit(state, context.account().as_str(), repository, &asset.digest)
                    .await;
            let sidecar_admitted = crate::trust::admit(
                state,
                context.account().as_str(),
                repository,
                &sidecar.digest,
            )
            .await;
            match (archive_admitted, sidecar_admitted) {
                (Ok(()), Ok(())) => {}
                (Err(crate::trust::Admission::Hidden), _)
                | (_, Err(crate::trust::Admission::Hidden)) => continue,
                (Err(other), _) | (_, Err(other)) => return Err(the_admission_error(other)),
            }
            // The sidecar has to be the sidecar of **this** artefact: the
            // digest it states is the digest of the file that is served next
            // to it. A sidecar that states another digest describes another
            // file, and the release it names is not servable: the client
            // would verify the artefact against a digest that is not its
            // own.
            let sidecar_bytes = store
                .get(&sidecar.digest)
                .await
                .map_err(|error| the_blob_error(&error))?;
            let Some(stated) = the_sidecar_digest(&sidecar_bytes) else {
                tracing::warn!(
                    target: "hodei_artifacts::raw",
                    repository = %repository.repo_key,
                    package = %name,
                    version = %version,
                    "an Aqua release is not servable: its sidecar states no SHA-256 digest"
                );
                continue;
            };
            if !stated.eq_ignore_ascii_case(asset.digest.value.as_str()) {
                tracing::warn!(
                    target: "hodei_artifacts::raw",
                    repository = %repository.repo_key,
                    package = %name,
                    version = %version,
                    stated = %stated,
                    "an Aqua release is not servable: its sidecar does not correspond to the artefact"
                );
                continue;
            }
            available = true;
        }
        if !available {
            // No release of this recipe is servable: it is not published, it
            // is not trusted, or its sidecar does not correspond to the
            // artefact. The recipe is withdrawn from the projection and the
            // rest of the catalog keeps being served.
            tracing::warn!(
                target: "hodei_artifacts::raw",
                repository = %repository.repo_key,
                package = %name,
                "an Aqua recipe is not projected: no release of it is servable"
            );
            continue;
        }
        let base_url = origin.trim_end_matches('/');
        let Some(mapping) = recipe.as_mapping_mut() else {
            return Err(RawApiError::NotFound);
        };
        mapping.insert(
            serde_yaml::Value::String("url".into()),
            serde_yaml::Value::String(format!(
                "{base_url}/repository/{}/mise/{name}/{}",
                repository.repo_key, validated.archive_template
            )),
        );
        let checksum = mapping
            .get_mut(serde_yaml::Value::String("checksum".into()))
            .and_then(serde_yaml::Value::as_mapping_mut)
            .ok_or(RawApiError::NotFound)?;
        checksum.insert(
            serde_yaml::Value::String("url".into()),
            serde_yaml::Value::String(format!(
                "{base_url}/repository/{}/mise/{name}/{}",
                repository.repo_key, validated.checksum_template
            )),
        );
        projected.push(recipe);
    }
    // The document that travels is a **new** one, and it has a single key:
    // the projection of the packages. The other keys of the first level of
    // the published manifest are dropped, and not carried.
    let mut served = serde_yaml::Mapping::new();
    served.insert(
        serde_yaml::Value::String("packages".into()),
        serde_yaml::Value::Sequence(projected),
    );
    let output = serde_yaml::to_string(&serde_yaml::Value::Mapping(served))
        .map_err(|_| RawApiError::NotFound)?;
    Ok(Some(serve_system_bytes(
        output.into_bytes(),
        "application/yaml; charset=utf-8",
        headers,
        head,
        correlation,
    )?))
}

/// The digest a sidecar states.
///
/// The sidecar is written by `sha256sum`, whose format is `<digest>  <file>`,
/// and a bare digest is read as well. The first line that says something
/// decides: a sidecar that says something else is not a sidecar, and the
/// release it names is not servable.
fn the_sidecar_digest(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let candidate = line.split_whitespace().next()?;
        if candidate.len() == 64 && candidate.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Some(candidate.to_ascii_lowercase());
        }
        return None;
    }
    None
}

/// The version list of a released tool, **derived** from what is committed.
///
/// Every asset under `{tool-directory}/` that lives **inside** a version
/// directory names that version: publishing
/// `mytool/1.0.0/mytool-1.0.0-linux-x64.tar.gz` is what makes `1.0.0`
/// appear in `mytool/versions.txt`. The list is a projection, and so it
/// cannot lie the way a kept index can: it cannot precede the files it
/// lists, it cannot outlive them, and it does not name a version whose
/// digests the trust gate does not serve.
///
/// An asset published **at** the `versions.txt` path wins: the derivation
/// only serves what the publisher did not publish explicitly. And the
/// projection is served by **hosted raw** repositories only: a proxy has
/// an upstream to answer for its versions, and a group composes what its
/// members serve.
///
/// `Ok(None)` says the path is not a derived list: the normal flow
/// answers, and a path that holds nothing keeps saying `404`.
async fn the_mise_version_list(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    headers: &HeaderMap,
    head: bool,
    correlation: &str,
) -> Result<Option<Response>, RawApiError> {
    if repository.format != RepositoryFormat::Raw || repository.mode != RepositoryMode::Hosted {
        return Ok(None);
    }
    let Some((tool_directory, file)) = asset_path.rsplit_once('/') else {
        return Ok(None);
    };
    if file != MISE_VERSION_LIST_FILE || tool_directory.is_empty() {
        return Ok(None);
    }
    // An asset published at the path wins: the projection is only asked
    // when the publisher did not put its own list there.
    if the_current_asset(state, context, &repository.repo_key, asset_path)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let (reader, _) = the_catalog(state)?;
    let assets = reader
        .assets_under(
            context.account().as_str(),
            &repository.repo_key,
            &format!("{tool_directory}/"),
        )
        .await
        .map_err(|error| match error {
            CatalogError::Denied { .. } => RawApiError::Forbidden,
            _ => RawApiError::Unavailable,
        })?;
    // The trust gate decides which digests may be served, and so which
    // versions may be named: a version whose files are quarantined is not
    // listed, and the installer cannot resolve what is not listed.
    let servable = crate::trust::servable(state, context.account().as_str(), repository)
        .await
        .map_err(the_admission_error)?;
    let mut versions: Vec<String> = assets
        .into_iter()
        .filter(|asset| {
            servable
                .as_ref()
                .is_none_or(|served| served.contains(&asset.digest.value))
        })
        .filter_map(|asset| the_version_segment(tool_directory, &asset.asset_path))
        .collect();
    versions.sort_unstable_by_key(|version| natural(version));
    versions.dedup();
    if versions.is_empty() {
        return Ok(None);
    }
    let mut body = String::new();
    for version in &versions {
        body.push_str(version);
        body.push('\n');
    }
    Ok(Some(serve_system_bytes(
        body.into_bytes(),
        "text/plain; charset=utf-8",
        headers,
        head,
        correlation,
    )?))
}

/// The version an asset names, if it names one.
///
/// The convention: the asset lives at `{tool-directory}/{version}/{file}`
/// — inside the directory of its version. An asset sitting directly under
/// the tool directory names no version, and neither does the list itself.
fn the_version_segment(tool_directory: &str, asset_path: &str) -> Option<String> {
    let rest = asset_path.strip_prefix(tool_directory)?.strip_prefix('/')?;
    let (version, file) = rest.split_once('/')?;
    if version.is_empty() || file.is_empty() {
        return None;
    }
    Some(version.to_string())
}

/// The key that orders versions the way a person reads them: `1.10`
/// comes after `1.9`, and what is not a number is compared as text.
///
/// The installer sorts on its own; this order is for whoever reads the
/// list with their eyes. It is deterministic, which is what a document
/// that names the releases of a tool owes.
fn natural(version: &str) -> Vec<(bool, u64, String)> {
    let mut key = Vec::new();
    let mut chunk = String::new();
    let mut chunk_has_digits = false;
    let mut flush = |chunk: &mut String, has_digits: &mut bool| {
        if chunk.is_empty() {
            return;
        }
        let number = if *has_digits {
            chunk.parse::<u64>().ok()
        } else {
            None
        };
        key.push(match number {
            Some(number) => (true, number, String::new()),
            None => (false, 0, std::mem::take(chunk)),
        });
        chunk.clear();
        *has_digits = false;
    };
    for character in version.chars() {
        if character.is_ascii_digit() {
            if !chunk_has_digits && !chunk.is_empty() {
                flush(&mut chunk, &mut chunk_has_digits);
            }
            chunk_has_digits = true;
            chunk.push(character);
        } else {
            if chunk_has_digits {
                flush(&mut chunk, &mut chunk_has_digits);
            }
            chunk.push(character);
        }
    }
    flush(&mut chunk, &mut chunk_has_digits);
    key
}

// ---------------------------------------------------------------------------
// Common plumbing of the operating system surfaces (apt, yum)
// ---------------------------------------------------------------------------

/// The common response of a document: status, body, type, etag,
/// common headers and `nosniff`. It is shared by apt and yum because the
/// HTTP contract is the same: deterministic bytes with conditionals.
pub(super) fn system_body_response(
    status: StatusCode,
    body: Vec<u8>,
    content_type: &str,
    etag: &str,
    correlation: &str,
) -> Response {
    let mut response = (status, Body::from(body)).into_response();
    apply_common_headers(&mut response, etag, correlation);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).expect("a content type"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// `If-None-Match`/`If-Match` against a document's etag: a 304
/// says it did not change; `None` says the caller must serve the
/// body. With HEAD no body is sent, only the size.
pub(super) fn system_conditional_read(
    etag: &str,
    headers: &HeaderMap,
    correlation: &str,
    head: bool,
    body: &[u8],
) -> Result<Option<Response>, RawApiError> {
    match conditional::the_read_condition(
        conditional::the_if_match(headers).as_deref(),
        conditional::the_if_none_match(headers).as_deref(),
        Some(etag),
    ) {
        conditional::ReadOutcome::Failed => Err(RawApiError::PreconditionFailed),
        conditional::ReadOutcome::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_common_headers(&mut response, etag, correlation);
            Ok(Some(response))
        }
        conditional::ReadOutcome::Serve => Ok(if head {
            let mut response = StatusCode::OK.into_response();
            apply_common_headers(&mut response, etag, correlation);
            if let Ok(value) = HeaderValue::from_str(&body.len().to_string()) {
                response.headers_mut().insert(header::CONTENT_LENGTH, value);
            }
            Some(response)
        } else {
            None
        }),
    }
}

/// Serves a derived document (index, header, signature): its etag is the
/// digest of the bytes that are answered, and the conditionals apply
/// over that same document.
pub(super) fn serve_system_bytes(
    bytes: Vec<u8>,
    content_type: &str,
    headers: &HeaderMap,
    head: bool,
    correlation: &str,
) -> Result<Response, RawApiError> {
    let digest = ContentDigest::of_bytes(&bytes);
    let etag = conditional::the_etag(&digest);
    if let Some(response) = system_conditional_read(&etag, headers, correlation, head, &bytes)? {
        return Ok(response);
    }
    Ok(system_body_response(
        StatusCode::OK,
        bytes,
        content_type,
        &etag,
        correlation,
    ))
}

/// Writes an immutable asset to the catalog. A conflict with the same
/// digest is the echo of an interrupted publication, not a
/// rewrite; with other bytes it is a 409 with the given reason.
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_system_asset(
    context: &VerifiedContext,
    writer: &dyn CatalogWriter,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    coordinates: PackageCoordinates,
    digest: ContentDigest,
    size_bytes: u64,
    conflict_message: &str,
    correlation: &str,
) -> Result<(), RawApiError> {
    let publication = Publication {
        repository: repository.repo_key.clone(),
        asset_path: asset_path.to_string(),
        coordinates,
        digest,
        size_bytes,
        tags: Vec::new(),
        actor: context.principal().subject().as_str().to_string(),
        correlation_id: correlation.to_string(),
        overwrite: false,
        precondition: None,
        subject: None,
    };
    match writer
        .publish(context.account().as_str(), publication)
        .await
    {
        Ok(_) => Ok(()),
        Err(CatalogError::Conflict { .. }) => Err(RawApiError::runtime(
            StatusCode::CONFLICT,
            conflict_message.to_string(),
        )),
        Err(error) => Err(the_publication_error(&error)),
    }
}

/// The zero moment: without publications, an index's date is that of the
/// epoch so that the document is deterministic.
pub(super) fn epoch_moment() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(0, 0).expect("the epoch is a valid moment")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    use async_trait::async_trait;
    use axum::body::to_bytes;
    use hodei_authz::{
        AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
        PrincipalId, VerifiedContext, verify_principal,
    };
    use hodei_catalog::{
        DigestScope, PackageCoordinates, Publication, RepositoryConfig, RepositoryDescriptor,
        RepositoryFormat, RepositoryMode,
    };
    use kernel::Hrn as CanonicalHrn;

    #[tokio::test]
    async fn usage_records_server_completion_and_bytes_without_claiming_client_receipt() {
        let usage = std::sync::Arc::new(crate::tiering::UsageObservations::default());
        let body = observed_body(
            Body::from("abc"),
            UsageTransfer {
                usage: usage.clone(),
                account: "a".into(),
                repository: "repo".into(),
                digest: "d".into(),
                origin: Default::default(),
                started: false,
                finished: false,
            },
        );
        assert_eq!(to_bytes(body, 10).await.unwrap().len(), 3);
        let windows = usage.snapshot("a", "repo", "d");
        assert_eq!(windows.len(), 1);
        assert_eq!(
            (
                windows[0].started,
                windows[0].completed,
                windows[0].bytes_emitted
            ),
            (1, 1, 3)
        );
        assert_eq!(windows[0].cancelled, 0);
        assert!(usage.snapshot("other", "repo", "d").is_empty());
    }

    #[tokio::test]
    async fn usage_records_drop_before_poll_as_cancelled_not_completed() {
        let usage = std::sync::Arc::new(crate::tiering::UsageObservations::default());
        let body = observed_body(
            Body::from("abc"),
            UsageTransfer {
                usage: usage.clone(),
                account: "a".into(),
                repository: "repo".into(),
                digest: "d".into(),
                origin: Default::default(),
                started: false,
                finished: false,
            },
        );
        drop(body);
        let windows = usage.snapshot("a", "repo", "d");
        assert_eq!(
            (
                windows[0].started,
                windows[0].completed,
                windows[0].cancelled
            ),
            (0, 0, 1)
        );
    }

    #[tokio::test]
    async fn usage_records_partial_drop_and_failed_stream_distinctly() {
        use futures_util::StreamExt;
        let usage = std::sync::Arc::new(crate::tiering::UsageObservations::default());
        let transfer = || UsageTransfer {
            usage: usage.clone(),
            account: "a".into(),
            repository: "repo".into(),
            digest: "d".into(),
            origin: Default::default(),
            started: false,
            finished: false,
        };
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"abc")),
            Ok(bytes::Bytes::from_static(b"def")),
        ]);
        let mut partial = observed_body(Body::from_stream(chunks), transfer()).into_data_stream();
        assert_eq!(partial.next().await.unwrap().unwrap().len(), 3);
        usage.update("a", "repo", "d", |entry| entry.last_access = Some(123));
        drop(partial);
        assert_eq!(usage.snapshot("a", "repo", "d")[0].last_access, Some(123));
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"xy")),
            Err(std::io::Error::other("read failed")),
        ]);
        assert!(
            to_bytes(observed_body(Body::from_stream(chunks), transfer()), 100)
                .await
                .is_err()
        );
        let window = usage.snapshot("a", "repo", "d").pop().unwrap();
        assert_eq!(
            (
                window.started,
                window.cancelled,
                window.failed,
                window.completed,
                window.bytes_emitted
            ),
            (2, 1, 1, 0, 5)
        );
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"abc")),
            Ok(bytes::Bytes::from_static(b"def")),
        ]);
        let mut complete = observed_body(Body::from_stream(chunks), transfer()).into_data_stream();
        assert_eq!(complete.next().await.unwrap().unwrap().len(), 3);
        usage.update("a", "repo", "d", |entry| entry.last_access = Some(123));
        assert_eq!(complete.next().await.unwrap().unwrap().len(), 3);
        assert!(complete.next().await.is_none());
        drop(complete);
        assert_eq!(usage.snapshot("a", "repo", "d")[0].last_access, Some(123));
    }

    #[tokio::test]
    async fn usage_router_observes_head_range_cache_and_completion() {
        use crate::quota::QuotaLimits;
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
        use hodei_hub::hot_cache::{HotBlobCache, HotCacheConfig};
        use tower::ServiceExt;

        let cache_dir = tempfile::tempdir().unwrap();
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Raw,
            "raw-hosted",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
            |state| {
                let source = state.content_store.clone().unwrap();
                let cache = HotBlobCache::open(
                    source,
                    HotCacheConfig::over(cache_dir.path().to_path_buf()),
                )
                .unwrap();
                state.with_content_store(std::sync::Arc::new(cache))
            },
        );
        let request = |method: &str, body: Body| {
            Request::builder()
                .method(method)
                .uri("/repository/raw-hosted/example.bin")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(body)
                .unwrap()
        };
        let published = harness
            .router
            .clone()
            .oneshot(request("PUT", Body::from("abc")))
            .await
            .unwrap();
        assert!(published.status().is_success(), "{}", published.status());
        let first = harness
            .router
            .clone()
            .oneshot(request("GET", Body::empty()))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(&to_bytes(first.into_body(), 10).await.unwrap()[..], b"abc");
        let usage_digest = ContentDigest::of_bytes(b"abc").to_string();
        harness
            .state
            .usage
            .update("acme", "raw-hosted", &usage_digest, |entry| {
                entry.last_access = None
            });
        let head = harness
            .router
            .clone()
            .oneshot(request("HEAD", Body::empty()))
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(to_bytes(head.into_body(), 10).await.unwrap().is_empty());
        assert!(
            harness
                .state
                .usage
                .snapshot("acme", "raw-hosted", &usage_digest)[0]
                .last_access
                .is_some()
        );
        let ranged = Request::builder()
            .method("GET")
            .uri("/repository/raw-hosted/example.bin")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::RANGE, "bytes=0-1")
            .body(Body::empty())
            .unwrap();
        let response = harness.router.clone().oneshot(ranged).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            &to_bytes(response.into_body(), 10).await.unwrap()[..],
            b"ab"
        );
        let rejected = Request::builder()
            .method("GET")
            .uri("/repository/raw-hosted/example.bin")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::RANGE, "bytes=99-100")
            .body(Body::empty())
            .unwrap();
        let response = harness.router.clone().oneshot(rejected).await.unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        let digest = ContentDigest::of_bytes(b"abc").to_string();
        let window = harness
            .state
            .usage
            .snapshot("acme", "raw-hosted", &digest)
            .pop()
            .unwrap();
        assert_eq!(window.failed, 1);
        assert_eq!(
            (
                window.authorized,
                window.heads,
                window.ranges,
                window.started,
                window.completed,
                window.bytes_emitted
            ),
            (4, 1, 1, 2, 2, 5)
        );
        assert_eq!(
            (window.cache_misses, window.cache_hits, window.cache_unknown),
            (1, 1, 0)
        );

        harness
            .state
            .usage
            .update("acme", "secret-repo", &digest, |entry| entry.started = 999);
        harness
            .state
            .usage
            .update("other-account", "raw-hosted", &digest, |entry| {
                entry.started = 777
            });
        let ledger = std::sync::Arc::new(UsageLedger(ContentDigest::of_bytes(b"abc")));
        let gc =
            crate::gc::GcService::new(ledger, harness.store.clone(), std::time::Duration::ZERO)
                .unwrap();
        let ladder = crate::tiering::TieringConfig {
            cost_unit: "USD".into(),
            tiers: vec![crate::tiering::TierConfig {
                name: "hot".into(),
                monthly_cost_micro_per_gib: 1,
                min_age_secs: 0,
                min_size_bytes: 0,
                max_references: None,
            }],
            max_digests: 10,
            max_rows: 100,
            max_response_bytes: 16384,
            timeout_secs: 5,
            max_concurrent: 1,
            placement_enabled: false,
            usage_guard: None,
        };
        let base_state = harness.state.clone().with_gc(std::sync::Arc::new(gc));
        let state = base_state.clone().with_tiering(std::sync::Arc::new(
            crate::tiering::TieringAdvisor::new(ladder.clone()).unwrap(),
        ));
        let mut config = crate::config::AppConfig::default();
        config.security.raw_api_enabled = true;
        config.security.admin_api_enabled = true;
        let router = crate::router::build_router(state, &config);
        let request = Request::builder()
            .uri("/api/v1/storage/tiering/advice?repository=raw-hosted")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let advice = router.oneshot(request).await.unwrap();
        assert_eq!(advice.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(advice.into_body(), 16384).await.unwrap()).unwrap();
        let entry = &json["entries"][0];
        assert_eq!(entry["digest"], digest);
        assert_eq!(entry["observed_usage"]["totals"]["started"], 2);
        assert_eq!(entry["observed_usage"]["totals"]["bytes_emitted"], 5);
        assert!(
            entry["read_facts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|fact| fact["fact"] == "observed_stream_starts" && fact["value"] == 2)
        );
        assert!(
            entry["cost_provenance"]
                .as_str()
                .unwrap()
                .contains("not measured")
        );
        let mut guarded = ladder.clone();
        guarded.tiers.push(crate::tiering::TierConfig {
            name: "cold".into(),
            monthly_cost_micro_per_gib: 0,
            min_age_secs: 0,
            min_size_bytes: 0,
            max_references: None,
        });
        guarded.usage_guard = Some(crate::tiering::UsageGuard {
            recent_access_secs: 60,
            frequency_window_secs: 3600,
            min_observed_starts: 2,
        });
        let guard_minimum = crate::tiering::usage_guard_min_response_bytes();
        let mut too_small = guarded.clone();
        too_small.max_response_bytes = 1024;
        let error = crate::tiering::TieringAdvisor::new(too_small).unwrap_err();
        assert!(error.contains("usage_guard requires max_response_bytes"));
        println!("usage_guard_min_response_bytes={guard_minimum}");
        let mut budget_failures = Vec::new();
        for (isolate, expected) in [(false, "deferred"), (true, "unknown")] {
            for budget in [16384, guard_minimum] {
                let mut selected = guarded.clone();
                selected.max_response_bytes = budget;
                let mut state = base_state.clone().with_tiering(std::sync::Arc::new(
                    crate::tiering::TieringAdvisor::new(selected).unwrap(),
                ));
                if isolate {
                    state.usage = std::sync::Arc::new(crate::tiering::UsageObservations::default());
                    state
                        .usage
                        .update("acme", "secret-repo", &digest, |w| w.started = 999);
                    state
                        .usage
                        .update("other-account", "raw-hosted", &digest, |w| w.started = 777);
                }
                let router = crate::router::build_router(state, &config);
                let request = Request::builder()
                    .uri("/api/v1/storage/tiering/advice?repository=raw-hosted")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), budget).await.unwrap();
                println!(
                    "guard_state={expected} budget={budget} status={status} bytes={}",
                    bytes.len()
                );
                if status != StatusCode::OK {
                    budget_failures.push((expected, budget, status));
                    continue;
                }
                let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if budget == 16384 {
                    let mut compact = result.clone();
                    let entry = &mut compact["entries"][0];
                    let windows = entry["observed_usage"]["window_count"].clone();
                    let totals = entry["observed_usage"]["totals"].clone();
                    entry.as_object_mut().unwrap().remove("read_facts");
                    entry["observed_usage"] = serde_json::json!({"window_count": windows, "totals": totals, "coverage": "partial; process/repo; server only"});
                    println!(
                        "guard_state={expected} compact_required_bytes={}",
                        serde_json::to_vec(&compact).unwrap().len()
                    );
                }
                let item = &result["entries"][0];
                assert_eq!(item["base_recommended_tier"], "cold");
                assert_eq!(item["usage_guard"]["state"], expected);
                if isolate {
                    assert!(item["recommended_tier"].is_null());
                } else {
                    assert_eq!(item["recommended_tier"], "hot");
                }
            }
        }
        assert!(budget_failures.is_empty(), "{budget_failures:?}");
        harness
            .state
            .usage
            .seed_windows("acme", "raw-hosted", &digest, 24);
        let mut minimum = ladder;
        minimum.max_response_bytes = 1024;
        let state = base_state.with_tiering(std::sync::Arc::new(
            crate::tiering::TieringAdvisor::new(minimum).unwrap(),
        ));
        let router = crate::router::build_router(state, &config);
        let request = Request::builder()
            .uri("/api/v1/storage/tiering/advice?repository=raw-hosted")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(bytes.len() <= 1024);
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["entries"].as_array().unwrap().len(), 1);
        assert_eq!(body["entries"][0]["observed_usage"]["window_count"], 24);
        assert!(
            body["entries"][0]["observed_usage"]["coverage"]
                .as_str()
                .unwrap()
                .contains("partial")
        );
        let totals = &body["entries"][0]["observed_usage"]["totals"];
        for (field, expected) in [
            ("authorized", 48),
            ("heads", 72),
            ("ranges", 96),
            ("started", 24),
            ("completed", 120),
            ("failed", 144),
            ("cancelled", 168),
            ("bytes_emitted", 192),
            ("cache_hits", 216),
            ("cache_misses", 240),
            ("cache_mixed", 264),
            ("cache_unknown", 288),
        ] {
            assert_eq!(totals[field], expected, "{field}");
        }
        assert!(totals["last_access"].as_u64().is_some());
        println!("complete_24_windows_response_bytes={}", bytes.len());
    }

    struct UsageLedger(ContentDigest);

    #[async_trait]
    impl hodei_catalog::ContentLedger for UsageLedger {
        async fn content_roots(&self) -> Result<Vec<hodei_catalog::ContentRoot>, CatalogError> {
            Ok(Vec::new())
        }
        async fn holds(&self) -> Result<Vec<hodei_catalog::ContentHold>, CatalogError> {
            Ok(Vec::new())
        }
        async fn place_hold(&self, _: &hodei_catalog::ContentHold) -> Result<(), CatalogError> {
            Err(CatalogError::unavailable("read only"))
        }
        async fn release_hold(&self, _: &str) -> Result<bool, CatalogError> {
            Err(CatalogError::unavailable("read only"))
        }
        async fn pending_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
            Ok(None)
        }
        async fn last_swept_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
            Ok(None)
        }
        async fn open_run(&self, _: &hodei_catalog::GcRun) -> Result<(), CatalogError> {
            Err(CatalogError::unavailable("read only"))
        }
        async fn complete_run(
            &self,
            _: &str,
            _: u64,
            _: u64,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), CatalogError> {
            Err(CatalogError::unavailable("read only"))
        }
        async fn record_deletion(&self, _: &hodei_catalog::GcDeletion) -> Result<(), CatalogError> {
            Err(CatalogError::unavailable("read only"))
        }
        async fn deletion_of(
            &self,
            _: &ContentDigest,
        ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
            Ok(None)
        }
        fn supports_fenced_pass(&self) -> bool {
            true
        }
        async fn root_page(
            &self,
            account: &str,
            after: Option<&str>,
            _: usize,
        ) -> Result<hodei_catalog::RootPage, CatalogError> {
            let roots = if account == "acme" && after.is_none() {
                vec![hodei_catalog::ContentRoot {
                    kind: hodei_catalog::RootKind::Asset,
                    account: "acme".into(),
                    repository: "raw-hosted".into(),
                    subject: "example.bin".into(),
                    digest: self.0.clone(),
                }]
            } else {
                Vec::new()
            };
            Ok(hodei_catalog::RootPage {
                roots,
                has_more: false,
            })
        }
    }

    struct StaticAuth;
    #[async_trait]
    impl PrincipalAuthenticator for StaticAuth {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Ok(PrincipalClaims::new(
                PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                AccountId::new("acme").unwrap(),
            ))
        }
    }

    /// A context of a caller of the account.
    async fn the_context() -> VerifiedContext {
        VerifiedContext::from_principal(
            verify_principal(&StaticAuth, &Credentials::bearer("token"))
                .await
                .expect("a principal"),
        )
    }

    /// A repository of the account.
    fn the_repository() -> RepositoryDescriptor {
        let now = chrono::Utc::now();
        RepositoryDescriptor {
            repo_key: "raw-hosted".to_string(),
            account: "acme".to_string(),
            hrn: CanonicalHrn::from_string("hrn:hodei:artifacts:eu:acme:repository/raw-hosted")
                .unwrap(),
            format: RepositoryFormat::Raw,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig {
                version: 1,
                digest_scope: DigestScope::Global,
                config_settings: serde_json::json!({}),
            },
            created_at: now,
            updated_at: now,
        }
    }

    /// The conflict of a publication answers with its own message, and
    /// the message travels with the error instead of being leaked.
    #[tokio::test]
    async fn hsp434_the_publication_conflict_answers_with_its_own_message() {
        let catalog =
            std::sync::Arc::new(crate::upload_budget::test_support::InMemoryCatalog::default());
        catalog.add_repository(
            "acme",
            "raw-hosted",
            RepositoryFormat::Raw,
            serde_json::json!({}),
        );
        let coordinates = PackageCoordinates {
            package_name: "demo".to_string(),
            package_version: "1.0.0".to_string(),
        };
        let first = ContentDigest::of_bytes(b"the first bytes");
        catalog
            .publish(
                "acme",
                Publication {
                    repository: "raw-hosted".to_string(),
                    asset_path: "tools/hello.bin".to_string(),
                    coordinates: coordinates.clone(),
                    digest: first.clone(),
                    size_bytes: 14,
                    tags: Vec::new(),
                    actor: "alice".to_string(),
                    correlation_id: "hsp434".to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the path is occupied");

        let error = publish_system_asset(
            &the_context().await,
            catalog.as_ref(),
            &the_repository(),
            "tools/hello.bin",
            coordinates,
            ContentDigest::of_bytes(b"other bytes"),
            10,
            "demo is already published; a published version is immutable",
            "hsp434",
        )
        .await
        .expect_err("the publication is refused");
        match &error {
            RawApiError::Runtime { status, message } => {
                assert_eq!(*status, StatusCode::CONFLICT);
                assert!(
                    matches!(message, std::borrow::Cow::Owned(_)),
                    "the message is owned by the error and dies with it: {message:?}"
                );
            }
            other => panic!("a conflict is a conflict: {other:?}"),
        }
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body of the answer");
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            "demo is already published; a published version is immutable"
        );
    }

    /// The `Authorization` header of a header map, if there is one.
    fn the_authorization(headers: &HeaderMap) -> Option<String> {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    /// The `Basic` encoding of a credential.
    fn basic(login: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{login}:{password}"))
        )
    }

    #[test]
    fn a_basic_credential_travels_as_the_bearer_token_it_carries() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&basic("hodei", "the-token")).expect("a header"),
        );
        headers.insert(header::IF_MATCH, HeaderValue::from_static("\"etag\""));

        let compatible = the_compatible_headers(&headers);

        assert_eq!(
            the_authorization(&compatible),
            Some("Bearer the-token".to_string()),
            "the Basic password becomes the bearer token it carries"
        );
        // The rest of the headers travel untouched: only the credential
        // changes its transport.
        assert_eq!(compatible.get(header::IF_MATCH).unwrap(), "\"etag\"");
    }

    #[test]
    fn the_basic_scheme_is_case_insensitive() {
        for scheme in ["basic", "BASIC", "BaSiC"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&basic("hodei", "the-token").replacen("Basic", scheme, 1))
                    .expect("a header"),
            );
            assert_eq!(
                the_authorization(&the_compatible_headers(&headers)),
                Some("Bearer the-token".to_string()),
                "the scheme {scheme} is the same scheme"
            );
        }
    }

    #[test]
    fn a_bearer_header_is_not_touched() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str("Bearer the-token").expect("a header"),
        );
        assert_eq!(
            the_authorization(&the_compatible_headers(&headers)),
            Some("Bearer the-token".to_string()),
            "a bearer credential is exactly what the translation would say"
        );
    }

    #[test]
    fn a_scheme_that_is_not_basic_travels_untouched() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!(
                "Digest {}",
                base64::engine::general_purpose::STANDARD.encode("hodei:the-token")
            ))
            .expect("a header"),
        );
        assert_eq!(
            the_authorization(&the_compatible_headers(&headers)),
            Some(
                headers
                    .get(header::AUTHORIZATION)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            ),
            "another scheme is not this surface's business"
        );
    }

    #[test]
    fn a_basic_credential_that_cannot_be_decoded_travels_untouched() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic not-base64!!"),
        );
        assert_eq!(
            the_authorization(&the_compatible_headers(&headers)),
            Some("Basic not-base64!!".to_string()),
            "a broken credential is not made absent: the authenticator answers it"
        );
    }

    #[test]
    fn a_basic_credential_without_a_colon_travels_untouched() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("no-colon-here")
            ))
            .expect("a header"),
        );
        assert_eq!(
            the_authorization(&the_compatible_headers(&headers)),
            Some(
                headers
                    .get(header::AUTHORIZATION)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            ),
            "a credential without the separator is not a credential of this kind"
        );
    }

    #[test]
    fn a_basic_credential_with_an_empty_password_travels_untouched() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&basic("hodei", "")).expect("a header"),
        );
        assert_eq!(
            the_authorization(&the_compatible_headers(&headers)),
            Some(basic("hodei", "")),
            "an empty password is not a token, and nothing turns it into one"
        );
    }

    #[test]
    fn without_an_authorization_header_nothing_changes() {
        let headers = HeaderMap::new();
        assert_eq!(the_compatible_headers(&headers), headers);
    }

    #[test]
    fn the_version_segment_is_the_directory_a_file_lives_in() {
        let tool = "mise/hodei-hello";
        assert_eq!(
            the_version_segment(
                tool,
                "mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz"
            ),
            Some("1.0.0".to_string()),
        );
        // Deeper files live in the same version directory.
        assert_eq!(
            the_version_segment(tool, "mise/hodei-hello/1.1.0-rc.1/sub/dir/file.zip"),
            Some("1.1.0-rc.1".to_string()),
        );
    }

    #[test]
    fn an_asset_that_names_no_version_names_no_version() {
        let tool = "mise/hodei-hello";
        // At the tool level, without a version directory.
        assert_eq!(
            the_version_segment(tool, "mise/hodei-hello/versions.txt"),
            None
        );
        assert_eq!(the_version_segment(tool, "mise/hodei-hello/README"), None);
        // Outside the tool directory.
        assert_eq!(the_version_segment(tool, "other-tool/1.0.0/file.bin"), None);
        assert_eq!(
            the_version_segment(tool, "mise/other-tool/1.0.0/file.bin"),
            None
        );
        // At the repository root.
        assert_eq!(the_version_segment(tool, "file.bin"), None);
    }

    /// The origin the deployment declares in these tests.
    const ORIGIN: &str = "https://artifacts.example";

    /// A curated Aqua recipe, as YAML.
    fn a_recipe(url: &str, checksum_url: &str) -> serde_yaml::Mapping {
        let document = format!(
            r#"type: http
name: hodei-hello
url: "{url}"
checksum:
  type: http
  algorithm: sha256
  url: "{checksum_url}"
"#
        );
        a_recipe_document(&document)
    }

    /// A curated Aqua recipe, as a YAML document.
    fn a_recipe_document(document: &str) -> serde_yaml::Mapping {
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(document).expect("the recipe is a YAML mapping");
        parsed
            .as_mapping()
            .cloned()
            .expect("the recipe is a mapping")
    }

    /// The recipe of a release published under `mise/hodei-hello/`.
    fn the_valid_recipe() -> serde_yaml::Mapping {
        a_recipe(
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256",
        )
    }

    /// The validated recipe, with the names already taken.
    fn validate(
        recipe: &serde_yaml::Mapping,
        seen: &mut std::collections::BTreeSet<String>,
    ) -> Result<AquaRecipe, AquaRejection> {
        the_aqua_recipe(recipe, ORIGIN, "releases", seen)
    }

    #[test]
    fn a_valid_aqua_recipe_keeps_its_templates() {
        let mut seen = std::collections::BTreeSet::new();
        let recipe = validate(&the_valid_recipe(), &mut seen).expect("the recipe is valid");

        assert_eq!(recipe.name, "hodei-hello");
        assert_eq!(
            recipe.archive_template,
            "{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
        );
        assert_eq!(
            recipe.checksum_template,
            "{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
        );
        assert_eq!(
            recipe.archive_pattern,
            "hodei-hello-{{.Version}}-linux-x64.tar.gz"
        );
    }

    #[test]
    fn an_aqua_recipe_with_an_external_url_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe(
            "https://outside.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://outside.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256",
        );

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ExternalOrigin)
        );
    }

    #[test]
    fn an_aqua_recipe_of_another_repository_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe(
            "https://artifacts.example/repository/other/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://artifacts.example/repository/other/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256",
        );

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ForeignRepository)
        );
    }

    #[test]
    fn a_duplicated_aqua_recipe_name_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let first = the_valid_recipe();
        validate(&first, &mut seen).expect("the first recipe is valid");

        assert_eq!(
            validate(&first, &mut seen),
            Err(AquaRejection::DuplicateName),
            "a name that is already taken is refused"
        );
    }

    /// A curated Aqua recipe of a package whose name is the one given.
    ///
    /// The name is quoted, and the URL is spelled with the very same name:
    /// the URL of a recipe names the package it belongs to.
    fn a_recipe_named(name: &str) -> serde_yaml::Mapping {
        let document = format!(
            r#"type: http
name: "{name}"
url: "https://artifacts.example/repository/releases/mise/{name}/{{{{.Version}}}}/artefact-{{{{.Version}}}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/{name}/{{{{.Version}}}}/artefact-{{{{.Version}}}}-linux-x64.tar.gz.sha256"
"#
        );
        a_recipe_document(&document)
    }

    /// The name of a package may carry slashes.
    ///
    /// The client names a package that is not a tool of its own with
    /// `owner/repo`, and it warns when the name has no slash in it. The name
    /// is read as segments, and a segment has to hold a name that a path can
    /// hold. The name of a single word is still admitted.
    #[test]
    fn the_name_of_an_aqua_recipe_may_carry_slashes() {
        for name in ["owner/repo", "host/owner/repo", "hodei-hello"] {
            let mut seen = std::collections::BTreeSet::new();
            let recipe = a_recipe_named(name);

            let validated = validate(&recipe, &mut seen)
                .unwrap_or_else(|rejection| panic!("{name} is admitted: {rejection:?}"));

            assert_eq!(validated.name, name, "the name travels as it was written");
        }
    }

    /// The name of a package that a path cannot hold is refused.
    ///
    /// An empty segment, a segment that walks up, and a character that is
    /// not a letter, a digit, `-`, `_` or `.` are refused. The refusal is
    /// the same in every case: the name is not a name.
    #[test]
    fn the_name_of_an_aqua_recipe_that_walks_up_is_refused() {
        for name in [
            "owner//repo",
            "/owner",
            "owner/",
            "a/../b",
            "a/./b",
            "owner/repo?x",
            "owner/re po",
            "owner/re%2Fpo",
        ] {
            let mut seen = std::collections::BTreeSet::new();
            let recipe = a_recipe_named(name);

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::InvalidName),
                "{name} is refused"
            );
        }
    }

    /// The traversal is refused by the name, and not by the URL.    ///
    /// A name that walks up is refused before the URL of the recipe is even
    /// read: `url::Url::parse` normalizes the segments of a path, and a
    /// check on the normalized path would be a check on something the
    /// publisher did not write.
    #[test]
    fn a_name_that_walks_up_is_refused_before_the_url_is_read() {
        assert_eq!(the_aqua_name("a/../b"), None);
        assert_eq!(the_aqua_name("a/./b"), None);
        assert_eq!(the_aqua_name("owner/.."), None);
        assert_eq!(the_aqua_name(".."), None);
        assert_eq!(the_aqua_name("."), None);
        assert_eq!(the_aqua_name(""), None);
        assert_eq!(the_aqua_name("owner/repo"), Some("owner/repo".to_string()));
    }

    /// An alias is a name, and the client reads it as one.
    ///
    /// The client reads an alias as a map with a `name`
    /// (`registry_alias_name`) and ignores anything else. An alias that is
    /// not a name is refused here, so that a curator does not declare an
    /// alias that does not exist without being told.
    #[test]
    fn an_alias_that_is_not_a_name_is_refused() {
        let head = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
"#;
        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe_document(&format!("{head}aliases:\n  - name: example/alias\n"));
        assert!(
            validate(&recipe, &mut seen).is_ok(),
            "an alias that carries a name is admitted"
        );

        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe_document(&format!("{head}aliases:\n  - example/alias\n"));
        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::UnexpectedShape),
            "an alias that is not a name is refused: the client would ignore it"
        );

        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe_document(&format!(
            "{head}aliases:\n  - name: https://outside.example/x\n"
        ));
        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ExternalOrigin),
            "an alias that names another place is refused"
        );
    }

    /// A node that does not carry the key its shape requires is refused.
    ///
    /// The client parses the whole registry, and not recipe by recipe: a
    /// node that lacks a key its struct declares without a default would
    /// leave the consumer without a catalogue at all. The refusal is the
    /// one of an unknown key: the manifest is not served.
    #[test]
    fn an_aqua_recipe_with_a_node_that_lacks_a_required_key_is_rejected() {
        let head = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/artefact-{{.Version}}-linux-x64.tar.gz"
"#;
        let checksum = r#"checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/artefact-{{.Version}}-linux-x64.tar.gz.sha256"
"#;
        for (block, missing) in [
            ("files:\n  - src: \"artefact/bin/artefact\"\n", "name"),
            ("vars:\n  - default: value\n", "name"),
            ("format_overrides:\n  - goos: linux\n", "format"),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            let document = format!("{head}{checksum}{block}");
            let recipe = a_recipe_document(&document);

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::MissingKey(missing.to_string())),
                "a node without {missing} is refused, and the refusal names it"
            );
        }

        // The pattern of a checksum is a node of its own, and it needs its
        // own `checksum`.
        let mut seen = std::collections::BTreeSet::new();
        let document = format!("{head}{checksum}  pattern:\n    file: 'file'\n");
        let recipe = a_recipe_document(&document);

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::MissingKey(String::from("checksum"))),
            "a pattern without its checksum is refused"
        );
    }

    /// A node that carries the keys its shape requires is admitted.
    ///
    /// The complement of the rule above: a bound is a bound, and not a
    /// refusal of everything that nests.
    #[test]
    fn an_aqua_recipe_with_the_required_keys_is_admitted() {
        let mut seen = std::collections::BTreeSet::new();
        let document = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/artefact-{{.Version}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/artefact-{{.Version}}-linux-x64.tar.gz.sha256"
  pattern:
    checksum: 'checksum'
files:
  - name: artefact
    src: "artefact/bin/artefact"
vars:
  - name: flavour
    default: vanilla
format_overrides:
  - goos: linux
    format: tar.gz
"#;
        let recipe = a_recipe_document(document);

        assert!(
            validate(&recipe, &mut seen).is_ok(),
            "a recipe that carries the keys its shapes require is admitted"
        );
    }

    #[test]
    fn an_aqua_recipe_whose_sidecar_is_not_the_artefact_sidecar_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe(
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/other.sha256",
        );

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::SidecarMismatch)
        );
    }

    /// The keys that would make the client leave this deployment are refused.
    ///
    /// The list is the one the client reads: the identity of the package in
    /// GitHub, the place the versions are read from, and the four
    /// verifications against a third party. None of them is admitted, and
    /// the refusal names the key that was there.
    #[test]
    fn an_aqua_recipe_with_a_forbidden_key_is_rejected() {
        for key in [
            "github_artifact_attestations",
            "cosign",
            "slsa_provenance",
            "minisign",
            "version_source",
        ] {
            let mut seen = std::collections::BTreeSet::new();
            let document = format!(
                r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz.sha256"
{key}: {{}}
"#
            );
            let recipe = a_recipe_document(&document);

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::UnknownKey(key.to_string())),
                "{key} is refused, and the refusal names it"
            );
        }
        for key in ["repo_owner", "repo_name"] {
            let mut seen = std::collections::BTreeSet::new();
            let document = format!(
                r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz.sha256"
{key}: jdx
"#
            );
            let recipe = a_recipe_document(&document);

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::GitHubIdentity),
                "{key} is refused: it would ask GitHub"
            );
        }
    }

    /// A key that nobody knows is refused too.
    ///
    /// The allowlist is closed: a key that the client learns to read
    /// tomorrow is refused today, without anybody having to notice it.
    #[test]
    fn an_aqua_recipe_with_an_unknown_key_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let document = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
tomorrow: something
"#;
        let recipe = a_recipe_document(document);

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::UnknownKey(String::from("tomorrow")))
        );
    }

    /// The containment of the URLs reaches every level of the recipe.
    ///
    /// A URL that hides inside the replacements of a recipe or inside the
    /// replacements of a checksum is a URL the client would fetch, and it is
    /// refused like the one at the top.
    #[test]
    fn an_aqua_recipe_with_an_external_url_nested_in_the_recipe_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let document = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
replacements:
  linux-x86_64: "https://outside.example/other"
"#;
        let recipe = a_recipe_document(document);

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ExternalOrigin),
            "a URL inside the replacements of a recipe is a URL the client would fetch"
        );

        let mut seen = std::collections::BTreeSet::new();
        let document = r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
  replacements:
    linux-x86_64: "https://outside.example/other"
"#;
        let recipe = a_recipe_document(document);

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ExternalOrigin),
            "a URL inside the replacements of a checksum is a URL the client would fetch"
        );
    }

    /// The keys that the client reads, and that this profile does not admit.
    ///
    /// `overrides` and `version_overrides` carry a package of their own, with
    /// its own `url`; the projection only rewrites the `url` and the sidecar
    /// of the recipe of the first level, so the `url` of an override would
    /// only be checked by origin. `crate` is not a key of the package in
    /// `mise` 2026.8.6, and a key the client does not read does not belong
    /// to the allowlist.
    #[test]
    fn an_aqua_recipe_with_a_key_of_another_package_is_rejected() {
        for key in ["overrides", "version_overrides", "crate"] {
            let mut seen = std::collections::BTreeSet::new();
            let document = format!(
                r#"type: http
name: hodei-hello
url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz"
checksum:
  type: http
  algorithm: sha256
  url: "https://artifacts.example/repository/releases/mise/hodei-hello/{{{{.Version}}}}/hodei-hello-{{{{.Version}}}}-linux-x64.tar.gz.sha256"
{key}: []
"#
            );
            let recipe = a_recipe_document(&document);

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::UnknownKey(key.to_string())),
                "{key} is refused, and the refusal names it"
            );
        }
    }

    /// The port is part of the place.
    ///
    /// `https://artifacts.example` and `https://artifacts.example:443` are
    /// the same place, and `https://artifacts.example:8443` is another one.
    #[test]
    fn an_aqua_recipe_with_a_url_of_another_port_is_rejected() {
        let mut seen = std::collections::BTreeSet::new();
        let recipe = a_recipe(
            "https://artifacts.example:8443/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://artifacts.example:8443/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256",
        );

        assert_eq!(
            validate(&recipe, &mut seen),
            Err(AquaRejection::ExternalOrigin)
        );
    }

    /// A URL that carries a credential, a query or a fragment is refused.
    ///
    /// The credential would end up in the logs and in the lockfile of the
    /// client, and the query and the fragment would make the served URL say
    /// something that the projection does not know.
    #[test]
    fn an_aqua_recipe_with_a_url_that_carries_more_than_a_path_is_rejected() {
        for url in [
            "https://alice:secret@artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz",
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz?token=secret",
            "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz#other",
        ] {
            let mut seen = std::collections::BTreeSet::new();
            let recipe = a_recipe(
                url,
                "https://artifacts.example/repository/releases/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256",
            );

            assert_eq!(
                validate(&recipe, &mut seen),
                Err(AquaRejection::ForbiddenUrlShape),
                "{url} is refused"
            );
        }
    }

    /// The sidecar states the digest of the artefact it is next to.
    ///
    /// The format of `sha256sum` is read, and so is a bare digest. A sidecar
    /// that says anything else states no digest at all.
    #[test]
    fn the_sidecar_states_the_digest_of_the_artefact() {
        let digest = "a".repeat(64);

        assert_eq!(
            the_sidecar_digest(
                format!("{digest}  hodei-hello-1.0.0-linux-x64.tar.gz\n").as_bytes()
            ),
            Some(digest.clone())
        );
        assert_eq!(
            the_sidecar_digest(format!("{digest}\n").as_bytes()),
            Some(digest.clone())
        );
        assert_eq!(
            the_sidecar_digest(format!("{digest}  hodei-hello-1.0.0-linux-x64.tar.gz").as_bytes()),
            Some(digest)
        );
        assert_eq!(the_sidecar_digest(b""), None);
        assert_eq!(the_sidecar_digest(b"not a digest\n"), None);
        assert_eq!(the_sidecar_digest(b"0123  hodei-hello.tar.gz\n"), None);
    }
}
