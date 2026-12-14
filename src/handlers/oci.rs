//! The Hodei OCI Distribution surface, on the wire.
//!
//! `hodei-hub::oci` reads manifests as **types**; this is the
//! **protocol**: the `/v2` endpoints of the distribution, served from
//! the catalog and the byte store that already exist. There is no
//! image storage of its own: a manifest is an asset of the
//! repository, a blob is an asset the repository references, and a
//! tag is the mutable reference that the catalog resolves.
//!
//! The **pull** slice is the reads: `GET /v2/`, blobs and manifests
//! by digest and by tag, with type negotiation. The **push**
//! slice --upload sessions and the manifest-- is in
//! [`crate::oci::push`], and what both share --the error
//! dialect, the name, the digest, the path split-- is in
//! [`crate::oci`].
//!
//! The content's identity is the digest, and the tag never
//! becomes content: it is resolved and forgotten, and the response states
//! the resolved digest, so that a client that asked by tag knows
//! that what lies behind it is immutable.
//!
//! Errors speak **OCI**: an envelope with `code` and `message`, and the
//! codes are those of the dialect (BLOB_UNKNOWN, MANIFEST_UNKNOWN,
//! NAME_UNKNOWN, NAME_INVALID, DIGEST_INVALID). A repository of another
//! account is `NAME_UNKNOWN`, which does not say whether it exists elsewhere.

use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::app_state::AppState;
use crate::oci::failure::OciFailure;
use crate::oci::target::{Target, the_digest_of_reference, the_target};
use crate::oci::token::the_realm;
use crate::oci::{the_catalog, the_content_store, the_context, the_decision, the_repository};
use crate::public_url::TheOrigin;
use crate::resolution::{
    ResolutionError, the_verified_body, the_verified_error, the_verified_reader,
};
use hodei_catalog::RepositoryMode;

/// The manifest media types this registry serves.
///
/// They are those the OCI subset declares in code: the OCI image
/// manifest and the Docker one, the multi-platform index and the Docker
/// list, and the artifact manifest with its `subject`.
const SUPPORTED_MANIFESTS: &[&str] = hodei_hub::oci::SUPPORTED_MANIFESTS;

/// The header announcing the distribution API version.
const API_VERSION_HEADER: &str = "Docker-Distribution-API-Version";

/// The protocol ping: `GET /v2/`.
///
/// Authenticated like the rest of the surface; it does not look at repositories.
pub async fn version_check(
    State(state): State<AppState>,
    origin: TheOrigin,
    headers: HeaderMap,
) -> Result<Response, OciFailure> {
    let _ = the_context(&state, &headers)
        .await
        .map_err(|failure| failure.with_the_realm(the_realm(&origin)))?;
    let mut response = (StatusCode::OK, "{}".to_string()).into_response();
    response
        .headers_mut()
        .insert(API_VERSION_HEADER, HeaderValue::from_static("registry/2.0"));
    Ok(response)
}

/// The entry point of the surface.
///
/// The method and the path say which operation it is. The `GET` of an upload
/// session is the upload's **status**, not the read of a blob, and
/// so it is decided before reading.
pub async fn dispatch(
    State(state): State<AppState>,
    origin: TheOrigin,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
    request: axum::http::Request<Body>,
) -> Result<Response, OciFailure> {
    // The authentication challenge is set by the edge: the edge knows where
    // the deployment lives, and a `401` without a challenge does not tell the client how to
    // authenticate.
    let answer = match method {
        Method::GET | Method::HEAD => {
            if let Ok(Target::UploadSession { .. }) = the_target(uri.path()) {
                crate::oci::push::upload_status(state, uri, headers).await
            } else {
                content(state, uri, headers, method).await
            }
        }
        _ => crate::oci::push::mutate(state, uri, method, headers, request).await,
    };
    answer.map_err(|failure| failure.with_the_realm(the_realm(&origin)))
}

/// The distribution content: blobs and manifests.
///
/// GET and HEAD share a handler: HEAD gives the same headers
/// and brings no body, which is what the spec asks for and what a pull client
/// needs to know the size without downloading it.
pub async fn content(
    state: AppState,
    uri: OriginalUri,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, OciFailure> {
    let context = the_context(&state, &headers).await?;
    let head = method == Method::HEAD;

    // The name, the resource kind and the reference come from the raw
    // path: `/<name>/blobs/<digest>` or `/<name>/manifests/<reference>`,
    // where `<name>` may have levels (`team/demo`).
    let target = the_target(uri.path())?;
    match target {
        Target::Blob { name, reference } => {
            blob(&state, &context, &name, &reference, &headers, head).await
        }
        Target::Manifest { name, reference } => {
            manifest(&state, &context, &name, &reference, &headers, head).await
        }
        // The tag list and the referrers are not content: they are
        // questions about the repository, and the queries surface
        // answers them.
        Target::Tags { name } => {
            crate::oci::query::the_tags(
                &state,
                &context,
                &name,
                uri.query().unwrap_or(""),
                &headers,
            )
            .await
        }
        Target::Referrers { name, digest } => {
            crate::oci::query::the_referrers(
                &state,
                &context,
                &name,
                &digest,
                uri.query().unwrap_or(""),
            )
            .await
        }
        // The start of an upload and its session are not content: they are the
        // state of an upload, and are handled in the push surface.
        Target::UploadStart { .. } | Target::UploadSession { .. } => Err(OciFailure::unsupported(
            "an upload is not content of the repository",
        )),
    }
}

/// A blob of the repository, served by its digest.
///
/// The catalog reference is what authorizes serving: bytes that
/// are in the CAS but that the repository does not reference are not the
/// repository's content, and are answered as BLOB_UNKNOWN.
async fn blob(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    name: &str,
    reference: &str,
    headers: &HeaderMap,
    head: bool,
) -> Result<Response, OciFailure> {
    let digest = the_digest_of_reference(reference)?;

    let repository = the_repository(state, context, name).await?;
    the_decision(
        state,
        context,
        crate::actions::download_asset(),
        &repository,
    )?;

    // A proxy repository does not store what was published in it: it fetches it from
    // an upstream, with the distribution rules in front.
    if repository.mode == RepositoryMode::Proxy {
        return crate::oci::proxy::the_blob(
            state,
            context,
            &repository,
            name,
            &digest,
            headers,
            head,
        )
        .await;
    }

    // A group does not store what was published in it: it resolves it among its
    // members, in the order they are configured, and says which
    // member what is served came from. The resolution wins **one**
    // member and its row; the bytes -- when there is a body to serve --
    // come from the strict read bound to that row, never from a second
    // resolution (HSP-409).
    if repository.mode == RepositoryMode::Group {
        let resolution =
            crate::oci::group::the_blob(state, context, &repository, &digest, headers).await;
        let won = resolution.outcome?;
        if head {
            let store = the_content_store(state)?;
            match store.exists(&won.asset.digest).await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(OciFailure::blob_unknown(format!(
                        "the blob {digest} is not in the store"
                    )));
                }
                Err(_) => {
                    return Err(OciFailure::unavailable(format!(
                        "the blob {digest} cannot be looked up in the store"
                    )));
                }
            }
            let mut response = oci_metadata_response(
                won.asset.size_bytes,
                "application/octet-stream",
                &won.asset.digest.value,
            );
            the_group_headers(&mut response, &repository, &won.member.repo_key);
            return Ok(response);
        }
        let reader = the_verified_reader(state).map_err(the_verified_failure)?;
        let content = reader
            .the_whole(&won.asset.digest, Some(won.asset.size_bytes))
            .await
            .map_err(|error| the_verified_failure(the_verified_error(&error)))?;
        let mut response =
            oci_verified_response(content, "application/octet-stream", &won.asset.digest.value);
        the_group_headers(&mut response, &repository, &won.member.repo_key);
        return Ok(response);
    }

    // The asset row is the reference: without it, the blob is not
    // content of this repository, wherever its bytes are.
    let (reader, _) = the_catalog(state)?;
    let asset = reader
        .asset(context.account().as_str(), name, &format!("blobs/{digest}"))
        .await
        .map_err(|error| match error {
            hodei_catalog::CatalogError::Missing { .. } => {
                OciFailure::blob_unknown(format!("the repository does not reference {digest}"))
            }
            _other => OciFailure::unavailable("the catalog is not available"),
        })?;

    // The bytes served are those the **row** references, not those
    // the URL names. The URL's digest says **what** is requested; the row
    // says **what** there is. If those of the URL's digest were served, a
    // row that only names a path would serve another blob's content,
    // which may belong to another account: the CAS is a shared tree.
    //
    // That is why the response carries the digest of what is served, and why
    // a requested digest that is not the referenced one is a BLOB_UNKNOWN, not
    // bytes.
    if asset.digest.value != digest {
        return Err(OciFailure::blob_unknown(format!(
            "the repository does not reference {digest}"
        )));
    }
    crate::trust::admit(
        state,
        context.account().as_str(),
        &repository,
        &asset.digest,
    )
    .await
    .map_err(|admission| {
        the_admission_failure(
            admission,
            |digest| {
                OciFailure::blob_unknown(format!("the repository does not reference {digest}"))
            },
            &digest,
        )
    })?;

    // The HEAD is a question about the reference, not a read: the row
    // states the identity and the length, and the store confirms the
    // content is still there -- metadata only, never a body, never a
    // rehash (HSP-409).
    if head {
        let store = the_content_store(state)?;
        match store.exists(&asset.digest).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(OciFailure::blob_unknown(format!(
                    "the blob {digest} is not in the store"
                )));
            }
            Err(_) => {
                return Err(OciFailure::unavailable(format!(
                    "the blob {digest} cannot be looked up in the store"
                )));
            }
        }
        return Ok(oci_metadata_response(
            asset.size_bytes,
            "application/octet-stream",
            &digest,
        ));
    }

    // The GET serves through the strict read of the data plane
    // (HSP-405): the digest and the length of exactly what is about to
    // go out are checked before the first byte. A corrupted object is a
    // refusal, never content. The digest the response names is the one
    // that was verified -- the row's, which the URL asked for.
    let reader = the_verified_reader(state).map_err(the_verified_failure)?;
    let content = reader
        .the_whole(&asset.digest, Some(asset.size_bytes))
        .await
        .map_err(|error| the_verified_failure(the_verified_error(&error)))?;
    Ok(oci_verified_response(
        content,
        "application/octet-stream",
        &digest,
    ))
}

/// A manifest of the repository, by digest or by tag.
///
/// The tag is the mutable reference that the catalog resolves to the
/// coordinates; the content's identity remains the manifest's
/// digest, and the response states it in `Docker-Content-Digest`.
async fn manifest(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    name: &str,
    reference: &str,
    headers: &HeaderMap,
    head: bool,
) -> Result<Response, OciFailure> {
    let repository = the_repository(state, context, name).await?;
    the_decision(
        state,
        context,
        crate::actions::download_asset(),
        &repository,
    )?;

    // A proxy repository does not store what was published in it: it fetches it from
    // an upstream, with the distribution rules in front.
    if repository.mode == RepositoryMode::Proxy {
        return crate::oci::proxy::the_manifest(
            state,
            context,
            &repository,
            name,
            reference,
            headers,
            head,
        )
        .await;
    }

    // A group does not store what was published in it: it resolves it among its
    // members, in the order they are configured. The manifest is
    // served **whole** from a single member, and the response says which
    // member it came from.
    if repository.mode == RepositoryMode::Group {
        let resolution =
            crate::oci::group::the_manifest(state, context, &repository, reference, headers).await;
        let won = resolution.outcome?;
        let media_type = the_declared_media_type(&won.bytes)?;
        the_negotiation(headers, &media_type)?;
        let mut response = oci_bytes_response(won.bytes, &media_type, &won.digest.value, head);
        the_group_headers(&mut response, &repository, &won.member.repo_key);
        return Ok(response);
    }

    let (reader, _) = the_catalog(state)?;

    // The manifest's digest: the one the client names, or the one the
    // tag resolves to. The tag never becomes content: it is
    // resolved and forgotten, and the response states the resolved digest.
    let digest = if reference.contains(':') {
        the_digest_of_reference(reference)?
    } else {
        let tag = reader
            .tag(context.account().as_str(), name, reference)
            .await
            .map_err(|error| match error {
                hodei_catalog::CatalogError::Missing { .. } => the_unknown_manifest(reference),
                _other => OciFailure::unavailable("the catalog is not available"),
            })?
            .coordinates
            .package_version;
        the_digest_of_reference(&format!("sha256:{tag}"))?
    };

    let asset = reader
        .asset(
            context.account().as_str(),
            name,
            &format!("manifests/{digest}"),
        )
        .await
        .map_err(|error| match error {
            hodei_catalog::CatalogError::Missing { .. } => the_unknown_manifest(reference),
            _other => OciFailure::unavailable("the catalog is not available"),
        })?;

    // The bytes served are those the row references, not those the
    // URL names: as with blobs, the requested digest says **what** is
    // requested and the row says **what** there is.
    if asset.digest.value != digest {
        return Err(the_unknown_manifest(reference));
    }

    // The tag was already resolved to its target digest: what is admitted is
    // the digest, not the name. A tag that moved to another digest does not
    // inherit the previous one's grant.
    crate::trust::admit(
        state,
        context.account().as_str(),
        &repository,
        &asset.digest,
    )
    .await
    .map_err(|admission| {
        the_admission_failure(admission, |_| the_unknown_manifest(reference), &digest)
    })?;

    let store = the_content_store(state)?;
    let bytes = store.get(&asset.digest).await.map_err(|_| {
        OciFailure::manifest_unknown(format!("the manifest {digest} is not in the store"))
    })?;

    // The media type is stated by the manifest itself, not the client: the
    // manifest is the truth of what it is, and the client requests it with
    // `Accept`, it does not decide it.
    //
    // It is read from the JSON and not from `hodei_hub::oci::OciManifest::read`, which
    // only admits the OCI type: a Docker schema2 manifest is a
    // valid manifest, and the registry serves it with the type the
    // manifest declares.
    let media_type = the_declared_media_type(&bytes)?;

    // Negotiation, with the type this manifest declares: if the
    // client does not accept it, the error is unknown manifest and not
    // a 200 with a type it did not ask for.
    the_negotiation(headers, &media_type)?;
    debug_assert_eq!(
        bytes.len() as u64,
        asset.size_bytes,
        "the catalog and the store disagree about the size of the manifest"
    );

    Ok(oci_bytes_response(bytes, &media_type, &digest, head))
}

/// The 404 of a manifest, with the reference the client wrote.
///
/// It is the same for what does not exist, what is in quarantine and a
/// tag that points to nothing: the message never names the resolved
/// digest, which would say the content is there.
fn the_unknown_manifest(reference: &str) -> OciFailure {
    OciFailure::manifest_unknown(format!("the manifest {reference:?} is unknown"))
}

/// What is answered when the trust gate does not admit.
///
/// What is not admitted answers with the same OCI error as what does not exist
/// (`unknown`), so that the response does not say the content is there.
/// A ledger that does not respond is a 503: the unknown is not served.
fn the_admission_failure(
    admission: crate::trust::Admission,
    unknown: impl FnOnce(&str) -> OciFailure,
    digest: &str,
) -> OciFailure {
    match admission {
        crate::trust::Admission::Hidden => unknown(digest),
        crate::trust::Admission::Unavailable => {
            OciFailure::unavailable("the trust ledger is not available")
        }
    }
}

/// The media type the manifest declares.
///
/// The manifest is the truth of what it is: if it declares a type this
/// registry does not serve, the request fails with the OCI unknown-manifest
/// error, and not with a 200 pretending to be what the client asked for.
pub(crate) fn the_declared_media_type(bytes: &[u8]) -> Result<String, OciFailure> {
    let declared = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|manifest| {
            manifest
                .get("mediaType")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        });
    match declared {
        Some(media_type) if SUPPORTED_MANIFESTS.contains(&media_type.as_str()) => Ok(media_type),
        // A type this registry does NOT serve is not relabeled with another:
        // serving it with a different type is a 200 pretending to be what the
        // client asked for, and the client that asked for it did not receive it.
        Some(media_type) if hodei_hub::oci::UNSUPPORTED.contains(&media_type.as_str()) => Err(
            OciFailure::manifest_unknown(format!("the registry does not serve {media_type}")),
        ),
        // A type this registry does not know: it is not served either, for the
        // same reason. An arbitrary `Content-Type` in the response is
        // also a security problem: a browser navigating to the
        // URL would interpret the manifest as whatever it declares.
        Some(media_type) => Err(OciFailure::manifest_unknown(format!(
            "the registry does not serve {media_type}"
        ))),
        // A manifest may **omit** its `mediaType`: the media-spec
        // says that it is then inferred, and `helm push` omits it. The
        // inference is structural and only uses types this registry
        // serves: a JSON with `manifests` is an index, any other is
        // an image manifest. There is no relabeling of a declared
        // type: here there is nothing declared to contradict.
        None => {
            let kind = serde_json::from_slice::<serde_json::Value>(bytes)
                .ok()
                .and_then(|manifest| {
                    manifest
                        .get("manifests")
                        .and_then(|value| value.as_array())
                        .map(|_| "application/vnd.oci.image.index.v1+json")
                })
                .unwrap_or("application/vnd.oci.image.manifest.v1+json");
            debug_assert!(
                SUPPORTED_MANIFESTS.contains(&kind),
                "the inferred types must stay in the subset this registry serves"
            );
            Ok(kind.to_string())
        }
    }
}

/// Which member of a group served the content, and in which version of the
/// group's configuration it was resolved.
///
/// It goes in `X-Hodei-Resolved-From` and `X-Hodei-Group-Version`: whoever downloads
/// knows which repository what they have came from, and a different resolution
/// after reconfiguring the group is visible. It is the same convention the
/// raw surface uses.
fn the_group_headers(
    response: &mut Response,
    group: &hodei_catalog::RepositoryDescriptor,
    member: &str,
) {
    if let Ok(value) = HeaderValue::from_str(member) {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-hodei-resolved-from"),
            value,
        );
    }
    if let Ok(value) = HeaderValue::from_str(&group.config.version.to_string()) {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-hodei-group-version"),
            value,
        );
    }
}

/// The distribution's bytes response: the OCI headers and, on a
/// HEAD, no body.
fn oci_bytes_response(bytes: Vec<u8>, media_type: &str, digest: &str, head: bool) -> Response {
    let length = bytes.len() as u64;
    let mut response = if head {
        StatusCode::OK.into_response()
    } else {
        (StatusCode::OK, bytes).into_response()
    };
    the_oci_headers(&mut response, media_type, digest, length);
    response
}

/// The distribution's response over the **verified** content (HSP-409):
/// every byte of the body comes from what was verified, and the headers
/// name the digest and the length of that verification. The manifest
/// path does not use it: a manifest is a bounded read, not a blob.
pub(crate) fn oci_verified_response(
    content: hodei_hub::verified_read::VerifiedContent,
    media_type: &str,
    digest: &str,
) -> Response {
    let length = content.the_length();
    let mut response = (StatusCode::OK, the_verified_body(content)).into_response();
    the_oci_headers(&mut response, media_type, digest, length);
    response
}

/// The metadata answer of a HEAD (HSP-409): the identity and the length
/// the reference states, and no body -- nothing was read to build it.
pub(crate) fn oci_metadata_response(length: u64, media_type: &str, digest: &str) -> Response {
    let mut response = StatusCode::OK.into_response();
    the_oci_headers(&mut response, media_type, digest, length);
    response
}

/// The headers every content answer carries: the media type, the length,
/// the digest as ETag and as `Docker-Content-Digest`, and the no-sniff
/// guard.
fn the_oci_headers(response: &mut Response, media_type: &str, digest: &str, length: u64) {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(media_type).expect("the media type is a header value"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).expect("the length is a header value"),
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"sha256:{digest}\""))
            .expect("the digest is a header value"),
    );
    headers.insert(
        "Docker-Content-Digest",
        HeaderValue::from_str(&format!("sha256:{digest}")).expect("the digest is a header value"),
    );
    // A manifest is JSON. Without this, a browser navigating to the
    // URL would interpret the response as whatever the manifest declares.
    headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
}

/// The verified serving's verdicts, in the distribution dialect
/// (HSP-409). The seam translated them into [`ResolutionError`]; the
/// surface speaks OCI here, without inventing a verdict: the statuses
/// are the ones the raw surface answers, the codes the ones the dialect
/// has. Corruption is `unavailable`, never a 200 and never a
/// `BLOB_UNKNOWN` that would invite the group to walk to another member.
pub(crate) fn the_verified_failure(error: ResolutionError) -> OciFailure {
    match error {
        ResolutionError::NotFound => OciFailure::blob_unknown("the blob is not in the store"),
        // The stored object no longer matches the digest it is named by:
        // the read refused before a byte went out. It is not a miss.
        ResolutionError::Untrustworthy(reason) => OciFailure::unavailable(reason),
        ResolutionError::RangeNotSatisfiable(found) => {
            OciFailure::blob_upload_range_mismatch(format!(
                "the requested range does not exist; the content holds {found} bytes past its origin"
            ))
            .with_range(format!("0-{}", found.saturating_sub(1)))
        }
        // The explicit negatives of a strict read: the content does not
        // fit the declared spool, or the spool budget is saturated -- and
        // the saturation keeps the budget's retry advice whole.
        ResolutionError::PayloadTooLarge => OciFailure::storage_over_quota(
            "the blob does not fit the budget of the verified serving",
        ),
        ResolutionError::SpoolSaturated { retry_after_secs } => match retry_after_secs {
            Some(secs) => OciFailure::too_many_requests(
                "the verified serving is saturated; the strict read does not degrade",
                secs,
            ),
            None => OciFailure::unavailable(
                "the verified serving is saturated; the strict read does not degrade",
            ),
        },
        // No private spool place wired: verified serving refuses, it
        // never falls back to an unverified read.
        _ => OciFailure::unavailable("the verified serving could not run"),
    }
}

/// The negotiation of `Accept`.
///
/// A client that names no types (`*/*`, `application/*` or nothing) accepts
/// whatever there is. One that only names types this registry does not serve
/// receives the OCI unknown-manifest error, not a response that
/// pretends to be what it asked for.
///
/// The `Accept` is read **whole**: a client may send the type it
/// accepts in **several headers**, and each header may carry a list
/// separated by commas. Reading only the first header--which is what
/// a `get` does--leaves out the types the client does accept, and a real client
/// (the Docker CLI sends two: the index one and the image one)
/// is left without a manifest.
///
/// And the weight is respected: a `q=0` says the type is **not** accepted
/// (RFC 9110, section 12.5.1), and a rejected type is a type that cannot
/// be served. Without this, an `Accept: */*;q=0`--which is a "I accept
/// nothing"--would serve any manifest.
pub(crate) fn the_negotiation(headers: &HeaderMap, served: &str) -> Result<(), OciFailure> {
    let mut there_is_an_accept = false;
    let mut asked: Vec<&str> = Vec::new();
    for value in headers.get_all(header::ACCEPT).iter() {
        let Ok(value) = value.to_str() else {
            continue;
        };
        there_is_an_accept = true;
        for part in value.split(',') {
            let mut pieces = part.split(';');
            let media = pieces.next().unwrap_or("").trim();
            if media.is_empty() {
                continue;
            }
            // A `q=0` weight is a rejection: the type is in the list, but
            // the client says it does not want it.
            if pieces.any(the_weight_is_zero) {
                continue;
            }
            asked.push(media);
        }
    }
    if !there_is_an_accept {
        // Without `Accept` the client accepts whatever there is: that is what the
        // protocol says, and the type served is declared by the manifest.
        return Ok(());
    }
    if asked.is_empty() {
        // The client has named types and has rejected **all** of them: it
        // accepts none. Serving it ours would be answering with something
        // it said it does not want.
        return Err(OciFailure::manifest_unknown(format!(
            "the client accepts none of the media types this registry serves: {served}"
        )));
    }
    // The client accepts anything (`*/*`, `application/*`) or accepts
    // the type about to be served. What is NOT accepted is a client that
    // only names other types: serving it ours would be answering with
    // something it did not ask for.
    let accepts = asked
        .iter()
        .any(|media| *media == "*/*" || *media == "application/*" || *media == served);
    if accepts {
        return Ok(());
    }
    Err(OciFailure::manifest_unknown(format!(
        "the registry does not serve any of the media types the client accepts: {}",
        asked.join(", ")
    )))
}

/// Whether an `Accept` parameter is a `q=0` weight.
///
/// The weight is written `q=0` or `q=0.0`: both forms say the same thing, and
/// a weight that cannot be read is not a rejection.
fn the_weight_is_zero(parameter: &str) -> bool {
    let parameter = parameter.trim();
    let Some(weight) = parameter.strip_prefix("q=") else {
        return false;
    };
    weight
        .trim()
        .parse::<f64>()
        .is_ok_and(|weight| weight <= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const THE_SERVED: &str = "application/vnd.oci.image.manifest.v1+json";

    /// The headers of a request with an `Accept`.
    fn with_accept(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::ACCEPT,
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        headers
    }

    /// Without `Accept`, whatever there is is served.
    #[test]
    fn without_accept_the_registry_serves_what_it_has() {
        assert!(the_negotiation(&HeaderMap::new(), THE_SERVED).is_ok());
    }

    /// A client that accepts anything receives whatever there is.
    #[test]
    fn a_client_that_accepts_anything_is_served() {
        assert!(the_negotiation(&with_accept(&["*/*"]), THE_SERVED).is_ok());
        assert!(the_negotiation(&with_accept(&["application/*"]), THE_SERVED).is_ok());
    }

    /// A client that names the type being served receives the manifest.
    #[test]
    fn a_client_that_accepts_the_served_type_is_served() {
        assert!(the_negotiation(&with_accept(&[THE_SERVED]), THE_SERVED).is_ok());
    }

    /// A client that only names other types receives the protocol
    /// error, not a manifest it did not ask for.
    #[test]
    fn a_client_that_accepts_another_type_is_refused() {
        let headers = with_accept(&["application/vnd.oci.image.index.v1+json"]);
        assert!(the_negotiation(&headers, THE_SERVED).is_err());
    }

    /// The comma-separated list is read whole.
    #[test]
    fn a_comma_separated_list_is_read_whole() {
        let headers = with_accept(&["application/vnd.oci.image.index.v1+json, image/png"]);
        assert!(the_negotiation(&headers, "image/png").is_ok());
    }

    /// **Several** headers are read whole: the Docker CLI sends the index
    /// one and the image one, and with a single header the client is
    /// left without a manifest.
    #[test]
    fn several_accept_headers_are_read_whole() {
        let headers = with_accept(&["application/vnd.oci.image.index.v1+json", THE_SERVED]);
        assert!(the_negotiation(&headers, THE_SERVED).is_ok());
    }

    /// A `q=0` weight is a rejection: the type is not accepted.
    #[test]
    fn a_zero_weight_is_a_rejection() {
        let headers = with_accept(&["application/vnd.oci.image.index.v1+json;q=0"]);
        assert!(the_negotiation(&headers, THE_SERVED).is_err());
    }

    /// And a `*/*` with zero weight does not accept anything.
    #[test]
    fn a_zero_weight_on_everything_refuses_everything() {
        let headers = with_accept(&["*/*;q=0"]);
        assert!(the_negotiation(&headers, THE_SERVED).is_err());
    }

    /// A weight that is not zero is a preference, not a rejection.
    #[test]
    fn a_positive_weight_is_a_preference() {
        let headers = with_accept(&["application/vnd.oci.image.index.v1+json;q=0.8", THE_SERVED]);
        assert!(the_negotiation(&headers, THE_SERVED).is_ok());
    }

    /// Parameters other than the weight do not weigh: the type remains the
    /// one that is compared.
    #[test]
    fn a_parameter_is_not_a_weight() {
        let headers = with_accept(&["application/vnd.oci.image.manifest.v1+json;charset=utf-8"]);
        assert!(the_negotiation(&headers, THE_SERVED).is_ok());
    }

    // ───────────── the verified serving of blobs (HSP-409) ─────────────
    //
    // The reading double counts how many times the content itself was
    // asked. The contract under adoption: a HEAD never opens a body, a
    // GET asks the content exactly once, and a digest the repository
    // does not reference is not discovered.

    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use axum::body::Body;
    use hodei_catalog::{
        CatalogWriter, PackageCoordinates, Publication, RepositoryConfig, RepositoryDescriptor,
        RepositoryFormat, RepositoryMode,
    };
    use hodei_evidence::ContentDigest;
    use hodei_hub::blob::{
        BlobError, BlobReadSession, BlobStore, FileBlobStore, ReadPolicy, ReadRequest,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::config::AppConfig;
    use crate::quota::QuotaLimits;
    use crate::router::build_router;
    use crate::upload_budget::UploadBudgetLimits;
    use crate::upload_budget::test_support::{InMemoryCatalog, UploadTestHarness};

    /// The roomy budget of every case here: none of them is about
    /// saturation.
    fn the_roomy_limits() -> UploadBudgetLimits {
        UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 32 * 1024 * 1024,
            max_in_flight_bytes: 32 * 1024 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: std::time::Duration::from_secs(2),
            retry_after_secs: 1,
        }
    }

    /// The counting double: a native file store that counts how many
    /// times the **content** was asked -- whole reads, verifying reads
    /// and native session opens. Metadata questions (`exists`, `length`,
    /// `verify`) are not content asks.
    struct CountingStore {
        inner: FileBlobStore,
        gets: AtomicU64,
        get_withs: AtomicU64,
        session_opens: AtomicU64,
    }

    impl CountingStore {
        fn over(inner: FileBlobStore) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                inner,
                gets: AtomicU64::new(0),
                get_withs: AtomicU64::new(0),
                session_opens: AtomicU64::new(0),
            })
        }

        /// How many times the content was asked for, in any form.
        fn the_content_asks(&self) -> u64 {
            self.gets.load(Ordering::SeqCst)
                + self.get_withs.load(Ordering::SeqCst)
                + self.session_opens.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl BlobStore for CountingStore {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }

        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get(digest).await
        }

        async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
            self.inner.exists(digest).await
        }

        async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
            self.inner.begin().await
        }

        async fn get_with(
            &self,
            digest: &ContentDigest,
            policy: ReadPolicy,
        ) -> Result<Vec<u8>, BlobError> {
            self.get_withs.fetch_add(1, Ordering::SeqCst);
            self.inner.get_with(digest, policy).await
        }

        async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
            self.inner.length(digest).await
        }

        async fn read_range(
            &self,
            digest: &ContentDigest,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, BlobError> {
            self.inner.read_range(digest, offset, length).await
        }

        async fn open_read(
            &self,
            digest: &ContentDigest,
            request: ReadRequest,
        ) -> Result<Box<dyn BlobReadSession>, BlobError> {
            self.session_opens.fetch_add(1, Ordering::SeqCst);
            self.inner.open_read(digest, request).await
        }

        fn opens_read_sessions(&self) -> bool {
            self.inner.opens_read_sessions()
        }

        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }
    }

    /// One OCI service: a hosted repository, a counting CAS and a wired
    /// private spool, over the distribution routes.
    struct OciFixture {
        router: axum::Router,
        catalog: std::sync::Arc<InMemoryCatalog>,
        counting: std::sync::Arc<CountingStore>,
        _spool: tempfile::TempDir,
        _cas: tempfile::TempDir,
        _harness: UploadTestHarness,
    }

    /// Builds the fixture. The harness's own store stays wired but
    /// unused: the counting CAS is the one the service serves from.
    async fn the_oci_fixture() -> OciFixture {
        let spool = tempfile::tempdir().expect("the spool directory");
        let cas = tempfile::tempdir().expect("the cas directory");
        let counting =
            CountingStore::over(FileBlobStore::new(cas.path().join("cas")).expect("the cas store"));
        let counting_for_state = std::sync::Arc::clone(&counting) as std::sync::Arc<dyn BlobStore>;
        let spool_for_state = spool.path().to_path_buf();
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "images",
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
            move |state| {
                state
                    .with_content_store(counting_for_state)
                    .with_verified_spool_dir(spool_for_state)
            },
        );
        let mut config = AppConfig::default();
        config.security.oci_api_enabled = true;
        let router = build_router(harness.state.clone(), &config);
        OciFixture {
            router,
            catalog: std::sync::Arc::clone(&harness.catalog),
            counting,
            _spool: spool,
            _cas: cas,
            _harness: harness,
        }
    }

    /// The hexadecimal digest of the bytes, without the algorithm.
    fn the_hex(content: &[u8]) -> String {
        ContentDigest::of_bytes(content).value
    }

    /// Publishes a blob of the repository: bytes in the counting CAS and
    /// the row that references them at `blobs/<digest>`.
    async fn the_published_blob(fixture: &OciFixture, repo: &str, content: &[u8]) -> String {
        let hex = the_hex(content);
        fixture
            .counting
            .put(content)
            .await
            .expect("the blob stored");
        fixture
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: repo.to_string(),
                    asset_path: format!("blobs/{hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("blobs/{hex}"),
                        package_version: hex.clone(),
                    },
                    digest: ContentDigest::sha256(hex.clone()),
                    size_bytes: content.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the blob row");
        hex
    }

    /// A repository descriptor of the account, any mode.
    fn the_descriptor(
        repo_key: &str,
        mode: RepositoryMode,
        settings: Value,
    ) -> RepositoryDescriptor {
        let now = chrono::Utc::now();
        RepositoryDescriptor {
            repo_key: repo_key.to_string(),
            account: "acme".to_string(),
            hrn: kernel::Hrn::from_string(&format!(
                "hrn:hodei:artifacts:eu:acme:repository/{repo_key}"
            ))
            .expect("valid hrn"),
            format: RepositoryFormat::Oci,
            mode,
            config: RepositoryConfig {
                version: 1,
                digest_scope: hodei_catalog::DigestScope::Global,
                config_settings: settings,
            },
            created_at: now,
            updated_at: now,
        }
    }

    /// The request of the pull surface, with the test credential.
    fn the_request(method: axum::http::Method, uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                axum::http::header::HOST,
                axum::http::HeaderValue::from_static("127.0.0.1:3000"),
            )
            .header(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_static("Bearer test-token"),
            )
            .body(Body::empty())
            .expect("the request")
    }

    /// The whole body of a response.
    async fn the_bytes_of(response: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("the body")
            .to_vec()
    }

    /// The blob content of the fixtures: a deterministic pattern well
    /// under the small route of the verified read.
    fn a_blob() -> Vec<u8> {
        (0u16..4096)
            .map(|value| (value as u8).wrapping_add(7))
            .collect()
    }

    /// GET and HEAD of a hosted blob, measured: the body and the digest
    /// headers are exact, the GET asks the content **once**, and the
    /// HEAD -- the falsable question of the ficha -- asks for it **never**.
    #[tokio::test]
    async fn a_head_of_a_blob_does_not_open_the_body_and_a_get_asks_once() {
        let fixture = the_oci_fixture().await;
        let content = a_blob();
        let hex = the_published_blob(&fixture, "images", &content).await;
        let uri = format!("/v2/images/blobs/sha256:{hex}");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        let status = get.status();
        let got = the_bytes_of(get).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(got, content, "the body is the blob");
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "the GET asked the content exactly once"
        );

        let head = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::HEAD, &uri))
            .await
            .expect("the HEAD");
        assert_eq!(head.status(), axum::http::StatusCode::OK);
        let headers = head.headers().clone();
        assert_eq!(
            headers
                .get("Docker-Content-Digest")
                .and_then(|value| value.to_str().ok()),
            Some(format!("sha256:{hex}").as_str()),
            "the identity is the referenced digest"
        );
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(content.len().to_string().as_str()),
            "the length is the blob's"
        );
        assert_eq!(the_bytes_of(head).await, Vec::<u8>::new(), "no body");
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "HEAD opened the body: the metadata answer must not read the content"
        );
    }

    /// The group case: the blob is only in the second member, the first
    /// misses, the winner is named -- and the HEAD of the group, which
    /// resolves among the members, also never opens a body.
    #[tokio::test]
    async fn the_group_blob_names_the_winning_member_and_never_reads_for_a_head() {
        let fixture = the_oci_fixture().await;
        fixture
            .catalog
            .add_repository("acme", "member-a", RepositoryFormat::Oci, json!({}));
        fixture
            .catalog
            .add_repository("acme", "member-b", RepositoryFormat::Oci, json!({}));
        fixture
            .catalog
            .create_repository(
                "acme",
                the_descriptor(
                    "group",
                    RepositoryMode::Group,
                    json!({"group": {"members": ["member-a", "member-b"]}}),
                ),
            )
            .await
            .expect("the group");
        let content = a_blob();
        let hex = the_published_blob(&fixture, "member-b", &content).await;
        let uri = format!("/v2/group/blobs/sha256:{hex}");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        assert_eq!(get.status(), axum::http::StatusCode::OK);
        assert_eq!(
            get.headers()
                .get("x-hodei-resolved-from")
                .and_then(|value| value.to_str().ok()),
            Some("member-b"),
            "the winner is the member that has the reference"
        );
        assert_eq!(
            get.headers()
                .get("Docker-Content-Digest")
                .and_then(|value| value.to_str().ok()),
            Some(format!("sha256:{hex}").as_str()),
            "the digest of the winning member is served"
        );
        assert_eq!(the_bytes_of(get).await, content, "the body is the blob");
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "the group GET asked the content exactly once"
        );

        let head = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::HEAD, &uri))
            .await
            .expect("the HEAD");
        assert_eq!(head.status(), axum::http::StatusCode::OK);
        assert_eq!(
            head.headers()
                .get("x-hodei-resolved-from")
                .and_then(|value| value.to_str().ok()),
            Some("member-b"),
            "the HEAD resolves the winner too"
        );
        assert_eq!(
            head.headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(content.len().to_string().as_str())
        );
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "the group HEAD opened the body: it must resolve from metadata only"
        );
    }

    /// The strict promise (AC#1): a same-size mutation of the stored
    /// object -- invisible to the row -- is refused. The answer is not
    /// a 200 and not the mutated bytes: corruption never becomes
    /// content.
    #[tokio::test]
    async fn a_corrupted_blob_is_refused_and_never_served_as_content() {
        let fixture = the_oci_fixture().await;
        let content = a_blob();
        let hex = the_published_blob(&fixture, "images", &content).await;
        let uri = format!("/v2/images/blobs/sha256:{hex}");

        // The mutation only the digest sees: same length, one byte.
        let cas = FileBlobStore::new(fixture._cas.path().join("cas")).expect("the cas store");
        let path = cas.the_path_of(&ContentDigest::sha256(hex.clone()));
        let mut stored = std::fs::read(&path).expect("the stored blob");
        let middle = stored.len() / 2;
        stored[middle] ^= 0xff;
        std::fs::write(&path, &stored).expect("the tampered blob");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        assert_eq!(
            get.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "the corrupted object is a refusal, not content"
        );
        let body = the_bytes_of(get).await;
        assert_ne!(body, content, "the intact bytes were not served");
        assert_ne!(body, stored, "the mutated bytes were not served either");
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "the refusal is the verifying read's verdict, not a skipped read"
        );
    }

    /// The group over a **proxy** member: the hosted member misses, the
    /// proxy wins from its upstream, and the answer names the winning
    /// member, states its digest and asks the content exactly once.
    /// The member that won serves; nobody is consulted again.
    #[tokio::test]
    async fn the_group_through_a_proxy_member_preserves_the_winner() {
        let content = a_blob();
        let hex = the_hex(&content);
        let upstream = the_upstream(&content).await;
        let fixture = the_proxy_group_fixture(&upstream.base).await;
        fixture
            .catalog
            .add_repository("acme", "member-a", RepositoryFormat::Oci, json!({}));
        fixture
            .catalog
            .create_repository(
                "acme",
                the_descriptor(
                    "member-p",
                    RepositoryMode::Proxy,
                    json!({
                        "proxy": {
                            "upstream": {
                                "id": "oci-upstream",
                                "url": upstream.base,
                                "scopes": ["v2/"],
                            },
                            "cache": {
                                "ttl": {"metadata_secs": 0, "content_secs": 0},
                                "stale_if_error_secs": 3600,
                            },
                        }
                    }),
                ),
            )
            .await
            .expect("the proxy member");
        fixture
            .catalog
            .create_repository(
                "acme",
                the_descriptor(
                    "group",
                    RepositoryMode::Group,
                    json!({"group": {"members": ["member-a", "member-p"]}}),
                ),
            )
            .await
            .expect("the group");
        let uri = format!("/v2/group/blobs/sha256:{hex}");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        assert_eq!(get.status(), axum::http::StatusCode::OK);
        assert_eq!(
            get.headers()
                .get("x-hodei-resolved-from")
                .and_then(|value| value.to_str().ok()),
            Some("member-p"),
            "the winner is the proxy member the group resolved"
        );
        assert_eq!(
            get.headers()
                .get("Docker-Content-Digest")
                .and_then(|value| value.to_str().ok()),
            Some(format!("sha256:{hex}").as_str()),
            "the digest served is the one the winning member references"
        );
        assert_eq!(the_bytes_of(get).await, content, "the body is the blob");
        assert_eq!(
            fixture.counting.the_content_asks(),
            1,
            "the serving asked the content once; the fetch writes are not reads"
        );

        // And the group keeps the winner on a HEAD: metadata only.
        let head = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::HEAD, &uri))
            .await
            .expect("the HEAD");
        assert_eq!(head.status(), axum::http::StatusCode::OK);
        assert_eq!(
            head.headers()
                .get("x-hodei-resolved-from")
                .and_then(|value| value.to_str().ok()),
            Some("member-p"),
            "the HEAD resolves the same winner"
        );
        assert_eq!(
            head.headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(content.len().to_string().as_str())
        );
    }

    /// The manifest path is not a blob (HSP-409): a bounded read that
    /// keeps its media type and its negotiation. This is the guard that
    /// the adoption did not touch it.
    #[tokio::test]
    async fn the_manifest_keeps_its_media_type_and_its_bytes() {
        let fixture = the_oci_fixture().await;
        let manifest = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{},"layers":[]}"#;
        let hex = the_hex(manifest);
        fixture
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: "images".to_string(),
                    asset_path: format!("manifests/{hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("manifests/{hex}"),
                        package_version: hex.clone(),
                    },
                    digest: ContentDigest::sha256(hex.clone()),
                    size_bytes: manifest.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the manifest row");
        fixture
            .counting
            .put(manifest)
            .await
            .expect("the manifest stored");
        let uri = format!("/v2/images/manifests/sha256:{hex}");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        assert_eq!(get.status(), axum::http::StatusCode::OK);
        assert_eq!(
            get.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/vnd.oci.image.manifest.v1+json"),
            "the media type is the one the manifest declares"
        );
        assert_eq!(the_bytes_of(get).await, manifest.to_vec());
    }

    /// The lab upstream: a distribution registry on an ephemeral port
    /// that serves exactly one blob, the way the OCI proxy resolves it.
    struct UpstreamFixture {
        base: String,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn the_upstream(blob: &[u8]) -> UpstreamFixture {
        use axum::routing::get;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the upstream binds");
        let port = listener.local_addr().expect("local addr").port();
        let blob = blob.to_vec();
        let app = axum::Router::new().route(
            "/v2/member-p/blobs/{digest}",
            get(move || {
                let blob = blob.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/octet-stream")],
                        blob,
                    )
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the upstream serves");
        });
        UpstreamFixture {
            base: format!("http://127.0.0.1:{port}"),
            _server: server,
        }
    }

    /// The receipt ledger the lab plane records into: receipts are out
    /// of scope here, the case measures the serving, not the provenance.
    struct StubLedger;

    #[async_trait::async_trait]
    impl hodei_catalog::ProvenanceLedger for StubLedger {
        async fn record(
            &self,
            _receipt: &hodei_catalog::ProvenanceReceipt,
        ) -> Result<(), hodei_catalog::CatalogError> {
            Ok(())
        }

        async fn receipts_of(
            &self,
            _account: &str,
            _repository: &str,
            _asset_path: &str,
        ) -> Result<Vec<hodei_catalog::ProvenanceReceipt>, hodei_catalog::CatalogError> {
            Ok(Vec::new())
        }
    }

    /// The fixture of the proxy group: like the hosted one, with the
    /// egress plane wired so the proxy member can reach the lab
    /// upstream.
    async fn the_proxy_group_fixture(base: &str) -> OciFixture {
        let spool = tempfile::tempdir().expect("the spool directory");
        let cas = tempfile::tempdir().expect("the cas directory");
        let counting =
            CountingStore::over(FileBlobStore::new(cas.path().join("cas")).expect("the cas store"));
        let counting_for_state = std::sync::Arc::clone(&counting) as std::sync::Arc<dyn BlobStore>;
        let spool_for_state = spool.path().to_path_buf();
        let origin = url::Url::parse(base).expect("the upstream origin");
        let port = origin.port().unwrap_or_else(|| origin.port().unwrap_or(80));
        let policy =
            crate::proxy::egress::EgressPolicy::new(vec![crate::proxy::egress::AllowedHost {
                host: "127.0.0.1".to_string(),
                port: Some(port),
                allow_private: true,
                allow_http: true,
            }])
            .expect("the egress policy holds");
        let fetcher = crate::proxy::fetch::ProxyFetcher::new(
            policy,
            crate::proxy::fetch::FetchLimits::default(),
            4,
        );
        let plane = std::sync::Arc::new(crate::proxy::ProxyPlane::new(
            fetcher,
            std::sync::Arc::new(StubLedger),
        ));
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "unused",
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
            move |state| {
                state
                    .with_content_store(counting_for_state)
                    .with_verified_spool_dir(spool_for_state)
                    .with_proxy_plane(plane)
            },
        );
        let mut config = AppConfig::default();
        config.security.oci_api_enabled = true;
        let router = build_router(harness.state.clone(), &config);
        OciFixture {
            router,
            catalog: std::sync::Arc::clone(&harness.catalog),
            counting,
            _spool: spool,
            _cas: cas,
            _harness: harness,
        }
    }

    /// The negative: bytes that sit in the CAS but that the repository
    /// does not reference are not the repository's content. Neither GET
    /// nor HEAD discovers them, and neither reads the store for them.
    #[tokio::test]
    async fn a_digest_the_repository_does_not_reference_is_not_discovered() {
        let fixture = the_oci_fixture().await;
        let content = a_blob();
        let hex = the_hex(&content);
        fixture
            .counting
            .put(&content)
            .await
            .expect("the orphan bytes");
        let uri = format!("/v2/images/blobs/sha256:{hex}");

        let get = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::GET, &uri))
            .await
            .expect("the GET");
        assert_eq!(get.status(), axum::http::StatusCode::NOT_FOUND);
        let envelope = the_bytes_of(get).await;
        let envelope: Value = serde_json::from_slice(&envelope).expect("the envelope");
        assert_eq!(
            envelope["errors"][0]["code"], "BLOB_UNKNOWN",
            "the unreferenced digest is unknown, never served"
        );
        assert_eq!(
            fixture.counting.the_content_asks(),
            0,
            "the negative read the store"
        );

        let head = fixture
            .router
            .clone()
            .oneshot(the_request(axum::http::Method::HEAD, &uri))
            .await
            .expect("the HEAD");
        assert_eq!(head.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            head.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json"),
            "the HEAD keeps the envelope's headers even though it carries no body"
        );
        assert_eq!(
            the_bytes_of(head).await,
            Vec::<u8>::new(),
            "the HEAD of a failed pull carried a body"
        );
        assert_eq!(
            fixture.counting.the_content_asks(),
            0,
            "the negative HEAD read the store"
        );
    }

    // ───────────── HEAD responses carry no body, including on errors ─────────────

    use crate::authorization::AuthorizerPort;
    use hodei_authz::{AuthorizationOutcome, AuthorizationRequest, DenyReason};
    use hodei_catalog::{CatalogError, TrustGrant, TrustLedger};

    /// An authorizer that denies every authorization request.
    struct DenyAllAuthorizer;

    impl AuthorizerPort for DenyAllAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Deny(DenyReason::NoMatchingPolicy)
        }
    }

    /// A blob store whose operations fail as unavailable.
    struct UnavailableStore;

    #[async_trait::async_trait]
    impl BlobStore for UnavailableStore {
        async fn put(&self, _: &[u8]) -> Result<ContentDigest, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn get(&self, _: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn exists(&self, _: &ContentDigest) -> Result<bool, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn get_with(
            &self,
            _: &ContentDigest,
            _: ReadPolicy,
        ) -> Result<Vec<u8>, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn length(&self, _: &ContentDigest) -> Result<u64, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn read_range(
            &self,
            _: &ContentDigest,
            _: u64,
            _: u64,
        ) -> Result<Vec<u8>, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        async fn open_read(
            &self,
            _: &ContentDigest,
            _: ReadRequest,
        ) -> Result<Box<dyn BlobReadSession>, BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }

        fn opens_read_sessions(&self) -> bool {
            false
        }

        async fn verify(&self, _: &ContentDigest) -> Result<(), BlobError> {
            Err(BlobError::Unavailable("the store is down".into()))
        }
    }

    /// A trust ledger with no active grants so trusted-channel reads stay hidden.
    struct EmptyTrustLedger;

    #[async_trait::async_trait]
    impl TrustLedger for EmptyTrustLedger {
        async fn grant(&self, _: &[TrustGrant]) -> Result<(), CatalogError> {
            Ok(())
        }

        async fn revoke_decision(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_decision_for_account(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_digest(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
            _: &str,
            _: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn active_grant(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            Ok(None)
        }

        async fn grants_of(&self, _: &str, _: &str) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(Vec::new())
        }
    }

    /// Builds an OCI request with optional bearer authentication and `Accept` header.
    fn oci_request(
        method: axum::http::Method,
        uri: &str,
        authenticated: bool,
        accept: Option<&str>,
    ) -> axum::http::Request<Body> {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                axum::http::header::HOST,
                axum::http::HeaderValue::from_static("127.0.0.1:3000"),
            );
        if authenticated {
            builder = builder.header(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_static("Bearer test-token"),
            );
        }
        if let Some(accept) = accept {
            builder = builder.header(
                axum::http::header::ACCEPT,
                axum::http::HeaderValue::from_str(accept).expect("valid accept header"),
            );
        }
        builder.body(Body::empty()).expect("valid request")
    }

    /// Publishes a manifest into the catalog and optionally into the CAS store.
    async fn publish_manifest(
        catalog: &InMemoryCatalog,
        store: Option<&dyn BlobStore>,
        repo: &str,
        bytes: &[u8],
    ) -> String {
        let hex = the_hex(bytes);
        if let Some(store) = store {
            store.put(bytes).await.expect("manifest stored");
        }
        catalog
            .publish(
                "acme",
                Publication {
                    repository: repo.to_string(),
                    asset_path: format!("manifests/{hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("manifests/{hex}"),
                        package_version: hex.clone(),
                    },
                    digest: ContentDigest::sha256(hex.clone()),
                    size_bytes: bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("manifest published");
        hex
    }

    /// Verifies that an error path returns identical status and protocol headers
    /// for GET and HEAD, an OCI JSON error envelope for GET, and an empty body
    /// for HEAD.
    async fn assert_error_head_is_bodyless(
        router: &axum::Router,
        label: &str,
        uri: &str,
        authenticated: bool,
        accept: Option<&str>,
        expected_status: StatusCode,
        expected_code: &str,
    ) {
        let get = router
            .clone()
            .oneshot(oci_request(Method::GET, uri, authenticated, accept))
            .await
            .expect("GET response");
        assert_eq!(get.status(), expected_status, "{label}: GET status");
        let get_headers = get.headers().clone();
        let get_body = the_bytes_of(get).await;
        let envelope: Value =
            serde_json::from_slice(&get_body).expect("GET error returns OCI JSON envelope");
        assert_eq!(
            envelope["errors"][0]["code"], expected_code,
            "{label}: GET error dialect code"
        );

        let head = router
            .clone()
            .oneshot(oci_request(Method::HEAD, uri, authenticated, accept))
            .await
            .expect("HEAD response");
        assert_eq!(head.status(), expected_status, "{label}: HEAD status");
        assert_eq!(
            head.headers().get(header::CONTENT_TYPE),
            get_headers.get(header::CONTENT_TYPE),
            "{label}: HEAD preserves Content-Type"
        );
        assert!(
            head.headers().contains_key(header::CONTENT_LENGTH),
            "{label}: HEAD preserves Content-Length header"
        );
        assert_eq!(
            head.headers().get(header::WWW_AUTHENTICATE),
            get_headers.get(header::WWW_AUTHENTICATE),
            "{label}: HEAD preserves WWW-Authenticate"
        );
        assert_eq!(
            head.headers().get(API_VERSION_HEADER),
            get_headers.get(API_VERSION_HEADER),
            "{label}: HEAD preserves Docker-Distribution-API-Version"
        );
        assert_eq!(
            the_bytes_of(head).await,
            Vec::<u8>::new(),
            "{label}: HEAD error must not carry a body"
        );
    }

    /// Every successful OCI HEAD endpoint (version check, blob, manifest, tags,
    /// referrers and upload status) preserves protocol headers and returns an
    /// empty body while GET carries the full payload.
    #[tokio::test]
    async fn oci_head_success_paths_preserve_headers_and_omit_body() {
        let fixture = the_oci_fixture().await;
        let blob_bytes = a_blob();
        let blob_hex = the_published_blob(&fixture, "images", &blob_bytes).await;
        let manifest_bytes = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{},"layers":[]}"#;
        let manifest_hex = publish_manifest(
            fixture.catalog.as_ref(),
            Some(fixture.counting.as_ref()),
            "images",
            manifest_bytes,
        )
        .await;

        // Version check: /v2/
        let v2_get = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::GET, "/v2/", true, None))
            .await
            .expect("GET /v2/");
        assert_eq!(v2_get.status(), StatusCode::OK);
        assert_eq!(
            v2_get
                .headers()
                .get(API_VERSION_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("registry/2.0")
        );
        assert_eq!(the_bytes_of(v2_get).await, b"{}");

        let v2_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, "/v2/", true, None))
            .await
            .expect("HEAD /v2/");
        assert_eq!(v2_head.status(), StatusCode::OK);
        assert_eq!(
            v2_head
                .headers()
                .get(API_VERSION_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("registry/2.0"),
            "HEAD /v2/ must preserve Docker-Distribution-API-Version"
        );
        assert_eq!(
            the_bytes_of(v2_head).await,
            Vec::<u8>::new(),
            "HEAD /v2/ must carry no body"
        );

        // Manifest HEAD
        let manifest_uri = format!("/v2/images/manifests/sha256:{manifest_hex}");
        let m_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, &manifest_uri, true, None))
            .await
            .expect("HEAD manifest");
        assert_eq!(m_head.status(), StatusCode::OK);
        assert_eq!(
            m_head
                .headers()
                .get("Docker-Content-Digest")
                .and_then(|v| v.to_str().ok()),
            Some(format!("sha256:{manifest_hex}").as_str())
        );
        assert_eq!(
            m_head
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some(manifest_bytes.len().to_string().as_str())
        );
        assert_eq!(the_bytes_of(m_head).await, Vec::<u8>::new());

        // Tags list HEAD vs GET
        let tags_get = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::GET, "/v2/images/tags/list", true, None))
            .await
            .expect("GET tags");
        assert_eq!(tags_get.status(), StatusCode::OK);
        let tags_body = the_bytes_of(tags_get).await;
        assert!(!tags_body.is_empty());

        let tags_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, "/v2/images/tags/list", true, None))
            .await
            .expect("HEAD tags");
        assert_eq!(tags_head.status(), StatusCode::OK);
        assert_eq!(
            tags_head
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(the_bytes_of(tags_head).await, Vec::<u8>::new());

        // Referrers HEAD vs GET
        let ref_uri = format!(
            "/v2/images/referrers/sha256:{manifest_hex}?artifactType=application/vnd.example.sbom.v1"
        );
        let ref_get = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::GET, &ref_uri, true, None))
            .await
            .expect("GET referrers");
        assert_eq!(ref_get.status(), StatusCode::OK);
        assert_eq!(
            ref_get
                .headers()
                .get("OCI-Filters-Applied")
                .and_then(|v| v.to_str().ok()),
            Some("artifactType")
        );
        assert!(!the_bytes_of(ref_get).await.is_empty());

        let ref_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, &ref_uri, true, None))
            .await
            .expect("HEAD referrers");
        assert_eq!(ref_head.status(), StatusCode::OK);
        assert_eq!(
            ref_head
                .headers()
                .get("OCI-Filters-Applied")
                .and_then(|v| v.to_str().ok()),
            Some("artifactType")
        );
        assert_eq!(the_bytes_of(ref_head).await, Vec::<u8>::new());

        // Active upload status HEAD vs GET
        let started = fixture
            .router
            .clone()
            .oneshot(oci_request(
                Method::POST,
                "/v2/images/blobs/uploads/",
                true,
                None,
            ))
            .await
            .expect("POST upload start");
        assert_eq!(started.status(), StatusCode::ACCEPTED);
        let location = started
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("upload Location header")
            .to_string();
        let upload_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, &location, true, None))
            .await
            .expect("HEAD upload status");
        assert_eq!(upload_head.status(), StatusCode::NO_CONTENT);
        assert!(upload_head.headers().contains_key("Docker-Upload-UUID"));
        assert!(upload_head.headers().contains_key(header::RANGE));
        assert_eq!(the_bytes_of(upload_head).await, Vec::<u8>::new());

        // Blob HEAD
        let blob_uri = format!("/v2/images/blobs/sha256:{blob_hex}");
        let b_head = fixture
            .router
            .clone()
            .oneshot(oci_request(Method::HEAD, &blob_uri, true, None))
            .await
            .expect("HEAD blob");
        assert_eq!(b_head.status(), StatusCode::OK);
        assert_eq!(the_bytes_of(b_head).await, Vec::<u8>::new());
    }

    /// Every OCI error path (auth, validation, not-found, media negotiation,
    /// unsupported method, authorization denial, trust admission and store
    /// failures) returns an empty body on HEAD while GET keeps the JSON error
    /// envelope and matching headers.
    #[tokio::test]
    async fn oci_head_error_paths_are_bodyless_while_get_keeps_envelope() {
        let fixture = the_oci_fixture().await;
        fixture
            .catalog
            .create_repository(
                "acme",
                the_descriptor(
                    "group",
                    RepositoryMode::Group,
                    json!({"group": {"members": ["images"]}}),
                ),
            )
            .await
            .expect("group repo");

        let manifest_bytes = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{},"layers":[]}"#;
        let manifest_hex = publish_manifest(
            fixture.catalog.as_ref(),
            Some(fixture.counting.as_ref()),
            "images",
            manifest_bytes,
        )
        .await;
        let unsupported_manifest = br#"{"schemaVersion":1,"mediaType":"application/vnd.docker.distribution.manifest.v1+json"}"#;
        let unsupported_hex = publish_manifest(
            fixture.catalog.as_ref(),
            Some(fixture.counting.as_ref()),
            "images",
            unsupported_manifest,
        )
        .await;
        let missing_hex = "0".repeat(64);
        let blob_uri = format!("/v2/images/blobs/sha256:{missing_hex}");
        let manifest_uri = format!("/v2/images/manifests/sha256:{manifest_hex}");
        let unsupported_uri = format!("/v2/images/manifests/sha256:{unsupported_hex}");
        let unknown_session_uri = "/v2/images/blobs/uploads/00000000-0000-0000-0000-000000000000";

        let cases: &[(&str, &str, bool, Option<&str>, StatusCode, &str)] = &[
            (
                "version check unauthenticated",
                "/v2/",
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "blob unauthenticated",
                &blob_uri,
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "manifest unauthenticated",
                &manifest_uri,
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "tags unauthenticated",
                "/v2/images/tags/list",
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "referrers unauthenticated",
                &format!("/v2/images/referrers/sha256:{missing_hex}"),
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "upload status unauthenticated",
                unknown_session_uri,
                false,
                None,
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
            ),
            (
                "invalid path",
                "/v2/images/not-a-resource",
                true,
                None,
                StatusCode::BAD_REQUEST,
                "NAME_INVALID",
            ),
            (
                "invalid blob digest",
                "/v2/images/blobs/sha256:not-hex",
                true,
                None,
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
            ),
            (
                "invalid referrers digest",
                "/v2/images/referrers/sha256:not-hex",
                true,
                None,
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
            ),
            (
                "invalid tags pagination",
                "/v2/images/tags/list?n=bad",
                true,
                None,
                StatusCode::BAD_REQUEST,
                "PAGINATION_NUMBER_INVALID",
            ),
            (
                "unknown repository",
                &format!("/v2/missing/blobs/sha256:{missing_hex}"),
                true,
                None,
                StatusCode::NOT_FOUND,
                "NAME_UNKNOWN",
            ),
            (
                "unknown blob",
                &blob_uri,
                true,
                None,
                StatusCode::NOT_FOUND,
                "BLOB_UNKNOWN",
            ),
            (
                "unknown manifest digest",
                &format!("/v2/images/manifests/sha256:{missing_hex}"),
                true,
                None,
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
            ),
            (
                "unknown manifest tag",
                "/v2/images/manifests/no-such-tag",
                true,
                None,
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
            ),
            (
                "manifest Accept mismatch",
                &manifest_uri,
                true,
                Some("application/vnd.oci.image.index.v1+json"),
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
            ),
            (
                "manifest Accept q=0 rejection",
                &manifest_uri,
                true,
                Some("*/*;q=0"),
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
            ),
            (
                "unsupported manifest mediaType",
                &unsupported_uri,
                true,
                None,
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
            ),
            (
                "unknown upload session",
                unknown_session_uri,
                true,
                None,
                StatusCode::NOT_FOUND,
                "BLOB_UPLOAD_UNKNOWN",
            ),
            (
                "upload start via HEAD",
                "/v2/images/blobs/uploads/",
                true,
                None,
                StatusCode::METHOD_NOT_ALLOWED,
                "UNSUPPORTED",
            ),
            (
                "upload status on read-only group",
                "/v2/group/blobs/uploads/00000000-0000-0000-0000-000000000000",
                true,
                None,
                StatusCode::METHOD_NOT_ALLOWED,
                "UNSUPPORTED",
            ),
        ];

        for &(label, uri, authenticated, accept, status, code) in cases {
            assert_error_head_is_bodyless(
                &fixture.router,
                label,
                uri,
                authenticated,
                accept,
                status,
                code,
            )
            .await;
        }

        // Authorization denial (403 DENIED)
        let denied_harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "images",
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
            |state| state.with_authorization(std::sync::Arc::new(DenyAllAuthorizer)),
        );
        let mut config = AppConfig::default();
        config.security.oci_api_enabled = true;
        let denied_router = build_router(denied_harness.state.clone(), &config);
        assert_error_head_is_bodyless(
            &denied_router,
            "authorization denied on blob",
            &blob_uri,
            true,
            None,
            StatusCode::FORBIDDEN,
            "DENIED",
        )
        .await;

        // Trust admission hidden (404) and trust ledger unavailable (503)
        let blob_bytes = a_blob();
        let blob_hex = the_hex(&blob_bytes);
        let hosted_blob_uri = format!("/v2/images/blobs/sha256:{blob_hex}");

        let hidden_harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "images",
            json!({"trust": {"serve": "trusted"}}),
            the_roomy_limits(),
            QuotaLimits::default(),
            |state| state.with_trust_ledger(std::sync::Arc::new(EmptyTrustLedger)),
        );
        hidden_harness
            .store
            .put(&blob_bytes)
            .await
            .expect("blob stored");
        hidden_harness
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: "images".to_string(),
                    asset_path: format!("blobs/{blob_hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("blobs/{blob_hex}"),
                        package_version: blob_hex.clone(),
                    },
                    digest: ContentDigest::sha256(blob_hex.clone()),
                    size_bytes: blob_bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("blob published");
        let hidden_manifest_hex = publish_manifest(
            hidden_harness.catalog.as_ref(),
            Some(hidden_harness.store.as_ref()),
            "images",
            manifest_bytes,
        )
        .await;
        let hidden_router = build_router(hidden_harness.state.clone(), &config);
        assert_error_head_is_bodyless(
            &hidden_router,
            "trusted channel hides ungranted blob",
            &hosted_blob_uri,
            true,
            None,
            StatusCode::NOT_FOUND,
            "BLOB_UNKNOWN",
        )
        .await;
        assert_error_head_is_bodyless(
            &hidden_router,
            "trusted channel hides ungranted manifest",
            &format!("/v2/images/manifests/sha256:{hidden_manifest_hex}"),
            true,
            None,
            StatusCode::NOT_FOUND,
            "MANIFEST_UNKNOWN",
        )
        .await;

        let no_ledger_harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "images",
            json!({"trust": {"serve": "trusted"}}),
            the_roomy_limits(),
            QuotaLimits::default(),
            |state| state,
        );
        no_ledger_harness
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: "images".to_string(),
                    asset_path: format!("blobs/{blob_hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("blobs/{blob_hex}"),
                        package_version: blob_hex.clone(),
                    },
                    digest: ContentDigest::sha256(blob_hex.clone()),
                    size_bytes: blob_bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("blob published");
        let no_ledger_router = build_router(no_ledger_harness.state.clone(), &config);
        assert_error_head_is_bodyless(
            &no_ledger_router,
            "trusted channel without ledger on blob",
            &hosted_blob_uri,
            true,
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
        )
        .await;
        assert_error_head_is_bodyless(
            &no_ledger_router,
            "trusted channel without ledger on tags",
            "/v2/images/tags/list",
            true,
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
        )
        .await;

        // Store failures: missing blob in CAS (404), missing manifest in CAS (404),
        // and unavailable store backend (503).
        let dangling_hex = the_hex(b"missing-from-cas");
        fixture
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: "images".to_string(),
                    asset_path: format!("blobs/{dangling_hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("blobs/{dangling_hex}"),
                        package_version: dangling_hex.clone(),
                    },
                    digest: ContentDigest::sha256(dangling_hex.clone()),
                    size_bytes: 16,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("dangling blob row");
        let dangling_manifest_hex =
            publish_manifest(fixture.catalog.as_ref(), None, "images", b"{}").await;
        assert_error_head_is_bodyless(
            &fixture.router,
            "blob missing in content store",
            &format!("/v2/images/blobs/sha256:{dangling_hex}"),
            true,
            None,
            StatusCode::NOT_FOUND,
            "BLOB_UNKNOWN",
        )
        .await;
        assert_error_head_is_bodyless(
            &fixture.router,
            "manifest missing in content store",
            &format!("/v2/images/manifests/sha256:{dangling_manifest_hex}"),
            true,
            None,
            StatusCode::NOT_FOUND,
            "MANIFEST_UNKNOWN",
        )
        .await;

        let down_harness = UploadTestHarness::new_wired(
            RepositoryFormat::Oci,
            "images",
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
            |state| state.with_content_store(std::sync::Arc::new(UnavailableStore)),
        );
        down_harness
            .catalog
            .publish(
                "acme",
                Publication {
                    repository: "images".to_string(),
                    asset_path: format!("blobs/{blob_hex}"),
                    coordinates: PackageCoordinates {
                        package_name: format!("blobs/{blob_hex}"),
                        package_version: blob_hex.clone(),
                    },
                    digest: ContentDigest::sha256(blob_hex.clone()),
                    size_bytes: blob_bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("blob published");
        let down_router = build_router(down_harness.state.clone(), &config);
        assert_error_head_is_bodyless(
            &down_router,
            "content store unavailable on blob",
            &hosted_blob_uri,
            true,
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
        )
        .await;
    }
}
