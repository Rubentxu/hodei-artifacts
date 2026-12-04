//! The packslip surface: the signed lists a `mise` client reads.
//!
//! The profile is written down at <https://packslip.dev/release/v1/> and a
//! client reads two documents from it:
//!
//! - the **release list** of a project, at
//!   `https://<host>/.well-known/packslip.json`, which says which
//!   versions the project has and points at the release document of each;
//! - the **approval list** of a project, at
//!   `https://<host>/.well-known/packslip/<project>.json`, which is what a
//!   stamper publishes: the versions *this* registry approves, signed with
//!   its own identity.
//!
//! Both are **projections**: they are derived from what is committed, they
//! are signed when they are served, and a version whose bundle or
//! artifact is not committed, or is not admitted by the trust gate, is not
//! named. The catalog scan and subsequent content reads are not an atomic
//! snapshot of concurrent publication or withdrawal changes.
//!
//! # The identity of each list
//!
//! The release list of Hodei's own project is signed with the **publisher**
//! key, and the approval lists are signed with the **stamper** key. The two
//! are different keys, so an approval can never be read as the signature of
//! the vendor whose release it approves: the signature of the vendor still
//! is what accredits the bundle, and Hodei's signature says that Hodei
//! approved it. The separation is not a promise of the documentation: the
//! deployment refuses to boot when the publisher, the stamper and the
//! vendor are not three different keys, or when two vendors are declared
//! with the same key.
//!
//! # The bytes
//!
//! The bundle and the artifacts are **not** served by this surface. They
//! are assets of a raw repository, and the raw surface serves them: the
//! same bytes the publisher gave, the same digest, the same trust gate.
//! This surface only signs the lists that point at them.
//!
//! # The maintained state
//!
//! The state the profile needs between publications — the sequence of the
//! list and the versions that were withdrawn — lives in the same raw
//! repository, under `packslip/{project}/sequence/{number}` and
//! `packslip/{project}/withdrawn/{version}`. It is **append-only**, and it
//! is append-only **by the profile** and not by the policy of the
//! repository: the deployment refuses to rewrite a published state and to
//! delete it, even in a repository that allows the replacement of its
//! content (`raw.replace = "allow"`). Publishing the next sequence or a new
//! withdrawal is a new address, and what is published is never replaced nor
//! erased.
//! A missing sequence or a withdrawal whose bytes cannot be read is a broken
//! publisher state and not the absence of state, and the lists are refused
//! instead of being signed without it.
//!
//! The state is also a **reserved namespace**: the withdrawals and the
//! sequences carry no signature of their own, and the deployment signs what
//! they say with its own identity, so they are not part of what an upload
//! permission buys. The state lives in the repository the profile publishes
//! in, in the account the profile signs over, and it is **append-only**
//! there: a withdrawal that could be rewritten could also be deleted, and a
//! withdrawal that could be deleted would put its release back in the signed
//! list as an active one.
//!
//! # The usage
//!
//! A publisher of the profile does three things, and all three are
//! publications to the raw repository of the profile:
//!
//! 1. it publishes the bundle of the release and its artifacts, under
//!    `packslip/{project}/{version}/`, **unaltered**: what the vendor
//!    delivered is what is served, byte for byte;
//! 2. it publishes the sequence of the list, under
//!    `packslip/{project}/sequence/{number}`, before the first list is
//!    served;
//! 3. it publishes the withdrawal of a version, under
//!    `packslip/{project}/withdrawn/{version}`, with the reason of the
//!    withdrawal.
//!
//! Hodei reads that state and signs two projections of it. It never writes
//! what a publisher wrote: the bundle is not rewritten, and the list is
//! signed when it is served.
//!
//! The publisher of all three is the account the profile signs over, and it
//! publishes that state in the repository the profile declares: a
//! repository is resolved in the account of whoever asks, so the state of
//! the deployment is out of the reach of any other account. The withdrawals
//! and the sequences are read by the deployment and signed with its
//! identity, and a withdrawal written in the state of the deployment would
//! be a withdrawal that the deployment signs as its own.
//!
//! # The rotation of the keys
//!
//! The three identities are three keys, and each one rotates on its own:
//!
//! - **Publisher**: it signs the release lists of Hodei's own project. The
//!   rotation publishes the new public key in the configuration and
//!   restarts. The clients that fixed the old key keep accepting the lists
//!   that were signed with it, so the window is **solapada**: the client
//!   pins the new key before the deployment stops using the old one.
//! - **Stamper**: it signs the approval lists of the projects of other
//!   vendors. The same window and the same reason: the approval lists that
//!   the clients already accepted keep being accepted with the old key.
//! - **Vendor**: it is the public key of the vendor, and it is added to
//!   `vendor_public_key_paths` before Hodei approves a release of that
//!   vendor. Without that key the approval list names no release of that
//!   vendor, because an approval of a release that nobody verified is not
//!   an approval.
//!
//! A rotation that is only done on the server makes the lists that the
//! deployment signs unreadable for the clients that fixed the old key.
//! That failure is loud, and it is the preferred one.

use axum::{
    extract::{OriginalUri, State},
    http::HeaderMap,
    response::Response,
};
use chrono::{DateTime, Utc};
use hodei_catalog::{CatalogError, RepositoryDescriptor, RepositoryFormat, RepositoryMode};

use crate::app_state::AppState;
use crate::handlers::raw::RawApiError;
use crate::handlers::{correlation_id, record_audit};
use crate::packslip::document::{self, Digest, Identity, ReleaseList, ReleaseRef, Subject};
use crate::packslip::profile::Signer;
use crate::packslip::{RELEASES, SEQUENCE, WITHDRAWN, the_origin_serves_the_project};
use crate::resolution::{
    the_admission_error, the_blob_error, the_catalog, the_content_store, the_context, the_decision,
    the_repository_of,
};

// The layout of a release is
// `packslip/{project}/{version}/packslip.sigstore.json` for the signed
// release document, and `packslip/{project}/{version}/{artifact}` for
// each artifact of the release. It is the layout of a raw repository and
// not a format of its own: the bundle is stored as it was given. The
// prefixes live in the module of the profile, so the surface and the
// namespace it reserves cannot drift apart.

/// The name of the signed release document.
const BUNDLE: &str = "packslip.sigstore.json";

// The maintained sequence of the list of a project.
//
// The sequence is intended to never go back; this reader does not enforce
// monotonic updates or atomically bind the sequence to withdrawals. A derived sequence would go back
// when the newest release is withdrawn, and the withdrawal would then
// never reach the client. The sequence is therefore **maintained**: the
// publisher writes it next to the releases, and Hodei reads it. It must be
// provisioned before the first list is served; absence is not evidence that
// a previous sequence was never published.
//
// The sequences are **append-only**, and it is the **profile** that makes
// them so and not the policy of the repository: the deployment refuses to
// rewrite a published sequence (`409`) and to delete it (`405`), even in a
// repository that allows the replacement of its content. Each sequence is a
// file of its own, at `packslip/{project}/sequence/{number}`, and the
// current sequence is the **highest** one published: a sequence that is
// published at a new address raises the number of the list, and no
// principal can lower it afterwards.
//
// The maintained withdrawals of a project.
//
// One file per withdrawn version, named with the version, whose content is
// the reason of the withdrawal. A withdrawn version stays in the list,
// marked as withdrawn, and the client refuses it. A version that simply
// disappeared would look like a version that never was.
//
// The name of the file is the version **as written**, and not a version
// that parses as semver: a withdrawal of `1.0` withdraws the release whose
// version is `1.0`, and a withdrawal that names no release is kept and
// reported rather than dropped. A withdrawal that is dropped is a
// withdrawal that never happens, and a release that stays listed as active
// is a release that anybody may install.
//
// Like the sequences, the withdrawals are **append-only**: a withdrawal is
// published once, and its reason is never rewritten, because a withdrawal
// that could be rewritten could also be erased.

/// The media type the lists are served with.
const CONTENT_TYPE: &str = "application/json";

/// `GET /.well-known/packslip.json`
///
/// The release list of the project the deployment publishes.
pub async fn release_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let headers = crate::handlers::raw::the_compatible_headers(&headers);
    let context = the_context(&state, &headers).await?;
    let outcome = the_release_list_of(&state, &context, &headers, &correlation).await;
    let result = match &outcome {
        Ok(_) => crate::audit::AuditResult::Allowed,
        Err(RawApiError::Forbidden) => crate::audit::AuditResult::Denied,
        Err(_) => crate::audit::AuditResult::Failed,
    };
    record_audit(
        &state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "packslip.release_list",
        &state.packslip.project,
        result,
        &correlation,
    );
    outcome
}

/// The release list of the project the deployment publishes.
async fn the_release_list_of(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, RawApiError> {
    let profile = &state.packslip;
    if profile.project.is_empty() {
        return Err(RawApiError::NotFound);
    }
    let Some(signer) = profile.publisher.as_ref() else {
        return Err(RawApiError::Unavailable);
    };
    // The list of a domain project is read at the host of the project, so
    // the project and the public address of the deployment must be the same
    // host: a list published for another host would be read from a place
    // where the deployment does not answer. The **host** is what is
    // compared, and not the whole address: a deployment that serves on a
    // port (`https://mytool.example.com:8443`) publishes the list of the
    // same host, and a comparison of the whole address would refuse to
    // serve a list that is read correctly.
    let origin = state
        .public_url
        .public_base_url()
        .ok_or(RawApiError::NotFound)?;
    if !the_origin_serves_the_project(&origin, &profile.project) {
        tracing::warn!(
            target: "hodei_artifacts::packslip",
            project = %profile.project,
            "the packslip project is not the host of the public address: the release list is not served"
        );
        return Err(RawApiError::NotFound);
    }
    // The repository is the one of the **deployment**, and never the one of
    // the caller: the list is signed by the identity of the deployment, and
    // a list that described the repository of whoever asked would be
    // indistinguishable from a list of the deployment's own releases.
    let repository = the_repository(state, &profile.account, &profile.repository).await?;
    the_list(
        state,
        context,
        &repository,
        &profile.account,
        &profile.project,
        signer,
        &[signer.public_key().clone()],
        true,
        headers,
        correlation,
    )
    .await
}

/// `GET /.well-known/packslip/{project}.json`
///
/// The approval list of a project: the releases of a vendor this registry
/// approves, signed with the identity of this registry.
pub async fn approval_list(
    State(state): State<AppState>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Result<Response, RawApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let headers = crate::handlers::raw::the_compatible_headers(&headers);
    let context = the_context(&state, &headers).await?;
    let project = the_project_of(uri.path());
    let outcome =
        the_approval_list_of(&state, &context, &headers, &correlation, project.clone()).await;
    let result = match &outcome {
        Ok(_) => crate::audit::AuditResult::Allowed,
        Err(RawApiError::Forbidden) => crate::audit::AuditResult::Denied,
        Err(_) => crate::audit::AuditResult::Failed,
    };
    record_audit(
        &state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "packslip.approval_list",
        project.as_deref().unwrap_or(""),
        result,
        &correlation,
    );
    outcome
}

/// The approval list of a project.
async fn the_approval_list_of(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    headers: &HeaderMap,
    correlation: &str,
    project: Option<String>,
) -> Result<Response, RawApiError> {
    let profile = &state.packslip;
    let Some(project) = project else {
        return Err(RawApiError::NotFound);
    };
    if profile.project.is_empty() {
        return Err(RawApiError::NotFound);
    }
    let Some(signer) = profile.stamper.as_ref() else {
        return Err(RawApiError::Unavailable);
    };
    if profile.vendors.is_empty() {
        // Without a vendor key there is nothing to verify against, and an
        // approval of a release nobody verified is not an approval.
        return Err(RawApiError::Unavailable);
    }
    // The repository is the one of the deployment, and not the one of the
    // caller: the approval list is signed by the identity of the deployment
    // and describes what the deployment holds and approves.
    let repository = the_repository(state, &profile.account, &profile.repository).await?;
    the_list(
        state,
        context,
        &repository,
        &profile.account,
        &project,
        signer,
        &profile.vendors,
        false,
        headers,
        correlation,
    )
    .await
}

/// The project a path of the approval surface names.
///
/// The path is `/.well-known/packslip/{project}.json`, and the project is
/// everything before the suffix. A path that does not name a project
/// names nothing.
///
/// The project is **one segment**, and this is not a formality: the state
/// of the profile is at `packslip/{proyecto}/...`, and the project of the
/// path is the project of that state. A project of two segments would read
/// a state at `packslip/a/b/...`, a shape that the reservation of the
/// state does not cover, and the reader and the reservation would not be
/// talking about the same thing.
fn the_project_of(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/.well-known/packslip/")?;
    let project = rest.strip_suffix(".json")?;
    if project.is_empty() || project.contains('/') {
        return None;
    }
    Some(project.to_string())
}

/// The repository of the profile, in the account the profile signs over.
///
/// The account is the one of the deployment and not the one of the caller:
/// the profile publishes the lists of **its own** project, and the identity
/// that signs them is the identity of the deployment.
async fn the_repository(
    state: &AppState,
    account: &str,
    repository: &str,
) -> Result<RepositoryDescriptor, RawApiError> {
    let descriptor =
        the_repository_of(state, account, repository, &[RepositoryFormat::Raw]).await?;
    if descriptor.mode != RepositoryMode::Hosted {
        // A proxy has an upstream to answer for its releases, and a group
        // composes what its members serve. Neither is a publisher.
        return Err(RawApiError::NotFound);
    }
    Ok(descriptor)
}

/// The list of a project, signed.
///
/// The versions come from what is committed: a version is named when its
/// release document is committed, when the document is signed by a key the
/// deployment trusts for that role, and when every artifact the document
/// names is committed with the digest the document states.
#[allow(clippy::too_many_arguments)]
async fn the_list(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    account: &str,
    project: &str,
    signer: &Signer,
    trusted: &[crate::packslip::PublicKey],
    own_artifacts: bool,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, RawApiError> {
    let origin = state
        .public_url
        .public_base_url()
        .ok_or(RawApiError::NotFound)?;
    // The permission is asked on the repository of the deployment: whoever
    // reads the signed list has to be allowed to read what it describes.
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let prefix = format!("{RELEASES}/{project}/");
    let (reader, _) = the_catalog(state)?;
    let assets = reader
        .assets_under(account, &repository.repo_key, &prefix)
        .await
        .map_err(|error| match error {
            CatalogError::Denied { .. } => RawApiError::Forbidden,
            _ => RawApiError::Unavailable,
        })?;
    // The trust gate decides which digests may be served, and so which
    // versions may be named: a release whose bundle was never promoted is
    // not in the list, and the client cannot resolve what is not listed.
    let servable = crate::trust::servable(state, account, repository)
        .await
        .map_err(the_admission_error)?;
    let store = the_content_store(state)?;

    let mut releases: Vec<ReleaseRef> = Vec::new();
    let mut subjects: Vec<Subject> = Vec::new();
    for asset in &assets {
        let Some(rest) = asset.asset_path.strip_prefix(&prefix) else {
            continue;
        };
        let Some((version, file)) = rest.split_once('/') else {
            continue;
        };
        if file != BUNDLE || version.is_empty() {
            continue;
        }
        if !the_admitted(servable.as_ref(), &asset.digest.value) {
            continue;
        }
        let bytes = store
            .get(&asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        // The signature of the release document is checked before anything
        // it says is believed: a bundle that does not verify under a trusted
        // key is not a release, and neither is the approval of it.
        let statement = match trusted
            .iter()
            .find_map(|key| document::verify(&bytes, key).ok())
        {
            Some(statement) => statement,
            None => {
                tracing::warn!(
                    target: "hodei_artifacts::packslip",
                    repository = %repository.repo_key,
                    project = %project,
                    version = %version,
                    "a packslip release is not listed: its signature does not verify under a trusted key"
                );
                continue;
            }
        };
        let release = match document::the_release(&statement) {
            Ok(release) => release,
            Err(_) => {
                tracing::warn!(
                    target: "hodei_artifacts::packslip",
                    repository = %repository.repo_key,
                    project = %project,
                    version = %version,
                    "a packslip release is not listed: the document is not a release document"
                );
                continue;
            }
        };
        if release.project != project || release.version != version {
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                repository = %repository.repo_key,
                project = %project,
                version = %version,
                declared_project = %release.project,
                declared_version = %release.version,
                "a packslip release is not listed: the document speaks about another release"
            );
            continue;
        }
        // Every artifact the document names must be committed, with the
        // digest the document states. A release that names an artifact that
        // is not there would send the client to a 404 after it has
        // accepted the signature.
        let expected = format!("{prefix}{version}/");
        let mut complete = true;
        for artifact in &release.artifacts {
            let Some(digest) = document::the_subjects(&statement)
                .into_iter()
                .find(|subject| subject.name == artifact.name)
                .map(|subject| subject.digest.sha256)
            else {
                complete = false;
                break;
            };
            let path = format!("{expected}{}", artifact.name);
            let Some(asset) = assets.iter().find(|candidate| candidate.asset_path == path) else {
                complete = false;
                break;
            };
            if !asset.digest.value.eq_ignore_ascii_case(&digest)
                || !the_admitted(servable.as_ref(), &asset.digest.value)
            {
                complete = false;
                break;
            }
            // The artifacts of a tool Hodei publishes are downloaded from
            // Hodei. A document that points somewhere else would take the
            // client out of this deployment, and a bundle is not rewritten
            // to say otherwise: such a release is not listed.
            if own_artifacts
                && let Some(url) = artifact.url.as_deref()
                && !url.starts_with(&format!(
                    "{origin}/repository/{}/{expected}",
                    repository.repo_key
                ))
            {
                complete = false;
                break;
            }
        }
        if !complete {
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                repository = %repository.repo_key,
                project = %project,
                version = %version,
                "a packslip release is not listed: an artifact it names is not committed as it says"
            );
            continue;
        }
        let packslip = format!(
            "{origin}/repository/{}/{prefix}{version}/{BUNDLE}",
            repository.repo_key
        );
        releases.push(ReleaseRef {
            version: version.to_string(),
            published_at: release.published_at.clone(),
            packslip: packslip.clone(),
            status: None,
            status_reason: None,
        });
        subjects.push(Subject {
            name: packslip,
            digest: Digest {
                sha256: asset.digest.value.clone(),
            },
        });
    }
    if releases.is_empty() {
        // No release of this project is servable. The list says so by not
        // existing: an empty list would be read as a project without
        // releases, and a withdrawn release would look like one that never
        // was.
        return Err(RawApiError::NotFound);
    }
    // The withdrawn versions stay in the list, marked as withdrawn: the
    // client refuses them, and it can say why.
    let yanked = the_withdrawals(store, &assets, &prefix).await?;
    for release in &mut releases {
        if let Some(reason) = yanked
            .iter()
            .find(|(version, _)| version == &release.version)
        {
            release.status = Some("yanked".to_string());
            release.status_reason = Some(reason.1.clone());
        }
    }
    for (version, _) in &yanked {
        // A withdrawal that names no release of this project is reported and
        // kept: it may be the withdrawal of a release that was never
        // published under this name, and dropping it would hide it.
        if !releases.iter().any(|release| &release.version == version) {
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                repository = %repository.repo_key,
                project = %project,
                version = %version,
                "a packslip withdrawal names a version that no release of this project carries: it applies to no release"
            );
        }
    }
    releases.sort_by(|left, right| the_version_order(&left.version, &right.version));
    let latest = the_latest(&releases);
    let now = Utc::now();
    let list = ReleaseList {
        project: project.to_string(),
        generated_at: the_timestamp(now),
        expires_at: the_timestamp(
            now + chrono::Duration::seconds(state.packslip.list_ttl_secs as i64),
        ),
        sequence: the_sequence(store, &assets, &prefix).await?,
        identity: Identity::of_key(signer.public_key()),
        latest,
        releases,
    };
    let statement = document::the_release_list_statement(&list, subjects);
    let bytes = signer.sign(&statement);
    crate::handlers::raw::serve_system_bytes(bytes, CONTENT_TYPE, headers, false, correlation)
}

/// Whether the digest is one the channel of the repository admits.
fn the_admitted(servable: Option<&std::collections::HashSet<String>>, digest: &str) -> bool {
    servable.is_none_or(|served| served.contains(digest))
}

/// The version the list recommends: the highest **active** one.
///
/// A withdrawn version is one the client refuses, and recommending it would
/// point the client at a release it cannot install. A list whose releases
/// are all withdrawn declares no recommendation at all: the pointer is
/// optional, and a pointer to a version the list does not carry would make
/// the list invalid.
fn the_latest(releases: &[ReleaseRef]) -> Option<String> {
    releases
        .iter()
        .rfind(|release| release.status.is_none())
        .map(|release| release.version.clone())
}

/// The versions of a project, in the order a person reads them.
fn the_version_order(left: &str, right: &str) -> std::cmp::Ordering {
    match (semver::Version::parse(left), semver::Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

/// Reads withdrawals without treating a broken catalog reference as no withdrawals.
///
/// An absent withdrawal is allowed for a project that has not withdrawn one.
/// The catalog does not record whether an absent withdrawal existed in the
/// past, and the **profile** does not let a withdrawal be rewritten: it is
/// published under the name of its version, its reason is immutable, and
/// the refusal to rewrite it is the profile's and not the policy of the
/// repository's.
///
/// The name of the file is the version **as written**: a withdrawal is not
/// dropped because its name does not parse as semver. A withdrawal of
/// `1.0` withdraws the release whose version is `1.0`, and a withdrawal
/// that names no release at all is kept and reported by the caller, because
/// a withdrawal that is discarded is a withdrawal that never happens.
async fn the_withdrawals(
    store: &std::sync::Arc<dyn hodei_hub::blob::BlobStore>,
    assets: &[hodei_catalog::AssetRecord],
    prefix: &str,
) -> Result<Vec<(String, String)>, RawApiError> {
    let directory = format!("{prefix}{WITHDRAWN}/");
    let mut withdrawals = Vec::new();
    for asset in assets {
        let Some(version) = asset.asset_path.strip_prefix(&directory) else {
            continue;
        };
        if version.is_empty() || version.contains('/') {
            // A name that is not a single file name cannot be the version
            // of a release, because a release version is a single segment
            // of the path of its bundle.
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                path = %asset.asset_path,
                "a packslip withdrawal is not named after a version: it is not read"
            );
            continue;
        }
        let bytes = store.get(&asset.digest).await.map_err(|error| {
            tracing::error!(
                target: "hodei_artifacts::packslip",
                %error,
                path = %asset.asset_path,
                digest = %asset.digest.value,
                "a withdrawal is unreadable"
            );
            RawApiError::Unavailable
        })?;
        let reason = std::str::from_utf8(&bytes).map_err(|error| {
            tracing::error!(
                target: "hodei_artifacts::packslip",
                %error,
                path = %asset.asset_path,
                digest = %asset.digest.value,
                "a withdrawal is not valid UTF-8"
            );
            RawApiError::Unavailable
        })?;
        if reason
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            tracing::error!(
                target: "hodei_artifacts::packslip",
                path = %asset.asset_path,
                digest = %asset.digest.value,
                "a withdrawal carries characters that are not allowed"
            );
            return Err(RawApiError::Unavailable);
        }
        withdrawals.push((
            version.to_string(),
            reason.trim().lines().next().unwrap_or_default().to_string(),
        ));
    }
    Ok(withdrawals)
}

/// Reads the current sequence of the list of a project.
///
/// The sequences are append-only: each one is a file named with its number,
/// and the current sequence is the highest one published. A sequence that
/// cannot be read, or a file that is not named after a number, is a broken
/// publisher state and not the absence of a sequence: the list is refused
/// instead of being signed with a sequence nobody published.
async fn the_sequence(
    store: &std::sync::Arc<dyn hodei_hub::blob::BlobStore>,
    assets: &[hodei_catalog::AssetRecord],
    prefix: &str,
) -> Result<u64, RawApiError> {
    let directory = format!("{prefix}{SEQUENCE}/");
    let mut current: Option<u64> = None;
    for asset in assets {
        let Some(name) = asset.asset_path.strip_prefix(&directory) else {
            continue;
        };
        if name.is_empty() || name.contains('/') {
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                path = %asset.asset_path,
                "a packslip sequence is not named after a number: it is not read"
            );
            continue;
        }
        let Ok(sequence) = name.parse::<u64>() else {
            tracing::warn!(
                target: "hodei_artifacts::packslip",
                path = %asset.asset_path,
                "a packslip sequence is not a number: it is not read"
            );
            continue;
        };
        // The content of the file is read as well: a sequence whose bytes
        // are gone is not a published sequence.
        store.get(&asset.digest).await.map_err(|error| {
            tracing::error!(
                target: "hodei_artifacts::packslip",
                %error,
                path = %asset.asset_path,
                digest = %asset.digest.value,
                "a sequence is unreadable"
            );
            RawApiError::Unavailable
        })?;
        current = Some(current.map_or(sequence, |known: u64| known.max(sequence)));
    }
    match current {
        Some(sequence) => Ok(sequence),
        None => {
            tracing::error!(
                target: "hodei_artifacts::packslip",
                directory = %directory,
                "no sequence is published for the project: the list is refused"
            );
            Err(RawApiError::Unavailable)
        }
    }
}

/// The timestamp of the profile: RFC 3339, in UTC.
fn the_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod withdrawal_tests {
    use super::*;
    use hodei_catalog::{AssetRecord, PackageCoordinates};
    use hodei_hub::blob::{BlobStore, FileBlobStore};
    use std::sync::Arc;

    fn record(path: &str, bytes: &[u8]) -> AssetRecord {
        AssetRecord {
            account: "acme".into(),
            repository: "raw".into(),
            asset_path: path.to_string(),
            coordinates: PackageCoordinates {
                package_name: "example.com".into(),
                package_version: "1.0.0".into(),
            },
            digest: hodei_evidence::ContentDigest::of_bytes(bytes),
            size_bytes: bytes.len() as u64,
            subject: None,
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn withdrawal_absence_and_valid_content_are_distinct_from_bad_text() {
        let tmp = tempfile::tempdir().unwrap();
        let file = Arc::new(FileBlobStore::new(tmp.path()).unwrap());
        let store: Arc<dyn BlobStore> = file.clone();
        let prefix = "packslip/example.com/";
        assert!(
            the_withdrawals(&store, &[], prefix)
                .await
                .unwrap()
                .is_empty()
        );
        let valid = b"withdrawn by the publisher\n";
        file.put(valid).await.unwrap();
        let path = format!("{prefix}withdrawn/1.0.0");
        assert_eq!(
            the_withdrawals(&store, &[record(&path, valid)], prefix)
                .await
                .unwrap(),
            vec![("1.0.0".into(), "withdrawn by the publisher".into())]
        );
        for invalid in [&b"\xff"[..], &b"reason\0"[..]] {
            file.put(invalid).await.unwrap();
            let broken = record(&path, invalid);
            assert!(matches!(
                the_withdrawals(&store, &[broken], prefix).await,
                Err(RawApiError::Unavailable)
            ));
        }
    }

    /// A withdrawal whose name is not strict semver is a withdrawal, and it
    /// is not dropped: the version is the name as written.
    #[tokio::test]
    async fn a_withdrawal_whose_version_is_not_semver_is_not_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let file = Arc::new(FileBlobStore::new(tmp.path()).unwrap());
        let store: Arc<dyn BlobStore> = file.clone();
        let prefix = "packslip/example.com/";
        // `1.0` is not strict semver, and it is a version the catalog can
        // name: a release published under that directory.
        let reason = b"withdrawn by the publisher\n";
        file.put(reason).await.unwrap();
        let path = format!("{prefix}withdrawn/1.0");
        assert_eq!(
            the_withdrawals(&store, &[record(&path, reason)], prefix)
                .await
                .unwrap(),
            vec![("1.0".into(), "withdrawn by the publisher".into())],
            "a withdrawal of a version that is not semver is read, and it withdraws that version"
        );
        // A name that is not a version at all is read as the version it
        // names, and it is kept: it is the caller's business to report it.
        let stray = record(&format!("{prefix}withdrawn/notes"), reason);
        assert_eq!(
            the_withdrawals(&store, &[stray], prefix).await.unwrap(),
            vec![("notes".into(), "withdrawn by the publisher".into())],
            "a withdrawal that names no release is kept, and not discarded"
        );
        // A name that is a path and not a file name cannot be the version
        // of a release, and it is not read.
        let nested = record(&format!("{prefix}withdrawn/1.0/notes"), reason);
        assert!(
            the_withdrawals(&store, &[nested], prefix)
                .await
                .unwrap()
                .is_empty(),
            "a withdrawal under a subdirectory names no version and is not read"
        );
    }

    /// The recommendation of the list is the highest **active** version: a
    /// withdrawn version is one the client refuses to install.
    #[test]
    fn the_latest_is_the_highest_active_version() {
        let release = |version: &str, yanked: bool| ReleaseRef {
            version: version.to_string(),
            published_at: "2026-12-03T09:00:00Z".to_string(),
            packslip: format!("https://example.com/{version}/packslip.sigstore.json"),
            status: yanked.then(|| "yanked".to_string()),
            status_reason: yanked.then(|| "withdrawn by the publisher".to_string()),
        };
        assert_eq!(
            the_latest(&[release("1.0.0", false), release("2.0.0", false)]),
            Some("2.0.0".to_string()),
            "the highest active version is the one recommended"
        );
        assert_eq!(
            the_latest(&[release("1.0.0", false), release("2.0.0", true)]),
            Some("1.0.0".to_string()),
            "a withdrawn version is not recommended: the client refuses it"
        );
        assert_eq!(
            the_latest(&[release("1.0.0", true)]),
            None,
            "a list with no active version recommends none"
        );
    }

    #[tokio::test]
    async fn sequence_requires_a_readable_number_including_at_bootstrap() {
        let tmp = tempfile::tempdir().unwrap();
        let file = Arc::new(FileBlobStore::new(tmp.path()).unwrap());
        let store: Arc<dyn BlobStore> = file.clone();
        let prefix = "packslip/example.com/";
        assert!(matches!(
            the_sequence(&store, &[], prefix).await,
            Err(RawApiError::Unavailable)
        ));
        let valid = b"1\n";
        file.put(valid).await.unwrap();
        let path = format!("{prefix}sequence/1");
        assert_eq!(
            the_sequence(&store, &[record(&path, valid)], prefix)
                .await
                .unwrap(),
            1
        );
        // The highest published sequence is the current one.
        let second = b"2\n";
        file.put(second).await.unwrap();
        let path_two = format!("{prefix}sequence/2");
        assert_eq!(
            the_sequence(
                &store,
                &[record(&path, valid), record(&path_two, second)],
                prefix
            )
            .await
            .unwrap(),
            2
        );
        // A file whose name is not a number is not a sequence.
        let stray = record(&format!("{prefix}sequence/notes"), valid);
        assert!(matches!(
            the_sequence(&store, &[stray], prefix).await,
            Err(RawApiError::Unavailable)
        ));
        // A sequence whose bytes are gone is not a published sequence.
        let absent = b"never stored";
        let missing = record(&format!("{prefix}sequence/3"), absent);
        assert!(matches!(
            the_sequence(&store, &[missing], prefix).await,
            Err(RawApiError::Unavailable)
        ));
    }
}
