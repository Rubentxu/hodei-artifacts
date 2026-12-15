//! The mirror of the upstream MCP registry (HSP-380): the synchronization
//! and the reading of what it synchronized.
//!
//! The surface is **two** surfaces and they answer different questions.
//!
//! - The **synchronization** is administrative: `POST
//!   /api/v1/mcp/mirror/sync` is behind the administrative gate, and it is
//!   the only thing that writes in the upstream's direction. It is
//!   paginated, idempotent and resumable, and it writes what the
//!   manufacturer published **verbatim**, with its provenance and a
//!   revision that starts **pending**.
//! - The **reading** is private: the listing answers only what is
//!   **approved**, and only what the upstream has not retired. It speaks
//!   the dialect of Hodei, not the dialect of the contract, because a
//!   mirror is not a registry: it says where every descriptor came from,
//!   who approved it, and what this deployment can do with its packages.
//!
//! # What it does not do
//!
//! It does not proxy a session of an MCP server, it does not download a
//! remote because a descriptor names one, and it does not execute any
//! instruction that comes with a descriptor. The destination of the
//! synchronization is the **configured** upstream, and the addresses of a
//! descriptor never decide where the service goes.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Extension, Json,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
    http::HeaderMap,
};
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    CatalogError, CatalogReader, CatalogWriter, PackageCoordinates, Precondition, Publication,
    RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode, mcp,
    mcp::mirror::{
        self, Approval, MirrorRecord, MirrorState, PackageLink, PackageState, Provenance,
        SyncReport, UpstreamStatus,
    },
};
use hodei_evidence::domain::content::ContentDigest;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::mcp::{Failure, the_resolution};
use crate::handlers::{correlation_id, record_audit, the_context};
use crate::mirror::MirrorPlane as Plane;

/// The maximum size of the body of a synchronization request.
const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// The region of the repositories of the deployment.
const DEFAULT_REGION: &str = "eu";

/// The attempts of a **conditional** write of the mirror: the write
/// carries the digest it read, and if the pointer moved under the writer,
/// it re-reads what the other writer left and tries again. The bound is
/// not a performance knob: past it the mirror stands down and says so,
/// because a writer that cannot win the race has no business overwriting
/// the decision that keeps beating it.
const MAX_WRITE_ATTEMPTS: usize = 4;

// ---------------------------------------------------------------------------
// The catalogue of the failure modes
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// The parameters
// ---------------------------------------------------------------------------

/// The parameters of a run of the synchronization.
#[derive(Debug, Default, Deserialize)]
pub struct SyncParameters {
    /// The maximum number of pages the run reads.
    max_pages: Option<usize>,
    /// The number of records a page brings.
    limit: Option<usize>,
}

/// The parameters of the listing of the mirror.
#[derive(Debug, Default, Deserialize)]
pub struct MirrorParameters {
    /// How many descriptors the page brings.
    limit: Option<String>,
    /// The identity the page starts behind, as the metadata of the page
    /// before named it (`name:version`). The cursor is the identity and not
    /// an offset: a page that follows it starts where the page before
    /// stopped, in the same order, whatever was written in between.
    cursor: Option<String>,
}

/// The decision of a revision.
#[derive(Debug, Deserialize)]
pub struct ReviewRequest {
    /// The decision: `approve` or `revoke`.
    decision: String,
    /// Why, if the reviewer says so.
    #[serde(default)]
    reason: Option<String>,
    /// The document digest the reviewer inspected, as the review queue served
    /// it. When it is declared, the decision only lands on the record whose
    /// document still carries that digest: approving (or revoking) anything
    /// other than what was inspected is refused with a `409` and nothing is
    /// written. Omitted, the decision reads the record as it is now.
    #[serde(default)]
    pub expected_digest: Option<String>,
}

// ---------------------------------------------------------------------------
// The synchronization
// ---------------------------------------------------------------------------

/// `POST /api/v1/mcp/mirror/sync`
///
/// One run of the synchronization: it reads the upstream **page by page**,
/// it stops at its limit, and it leaves behind the cursor and the
/// watermark that the next run continues from.
///
/// The run is **idempotent**: a page that is read twice writes nothing the
/// second time. It is **resumable**: a run that stops at the limit keeps the
/// cursor of the upstream and the watermark, and the next run asks the
/// upstream exactly the same thing.
pub async fn sync(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Json<Value>, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();

    let parameters = the_parameters(request).await?;
    let Some(plane) = state.mirror.as_ref() else {
        return Err(Failure::unavailable(
            "the mirror is not configured in this deployment",
        ));
    };
    let max_pages = match parameters.max_pages {
        None => plane.max_pages,
        Some(pages) if pages == 0 || pages > plane.max_pages => {
            return Err(Failure::bad_request(format!(
                "the number of pages must be between 1 and {}",
                plane.max_pages
            )));
        }
        Some(pages) => pages,
    };
    let limit = match parameters.limit {
        None => plane.page_limit,
        Some(limit) if limit == 0 || limit > mirror::MAX_PAGE_LIMIT => {
            return Err(Failure::bad_request(format!(
                "the number of records must be between 1 and {}",
                mirror::MAX_PAGE_LIMIT
            )));
        }
        Some(limit) => limit,
    };

    let (report, pending) = match synchronize(&state, &context, plane, max_pages, limit).await {
        Ok(report) => report,
        Err(failure) => {
            record_audit(
                &state,
                &actor,
                &account,
                "mcp.mirror.sync",
                &plane.upstream.id,
                AuditResult::Denied,
                &correlation,
            );
            return Err(failure);
        }
    };

    record_audit(
        &state,
        &actor,
        &account,
        "mcp.mirror.sync",
        &plane.upstream.id,
        AuditResult::Allowed,
        &correlation,
    );

    Ok(Json(json!({
        "upstream": plane.upstream.id,
        "report": report,
        "pending": pending,
    })))
}

/// The body of a synchronization request, as it arrives.
///
/// The body may be **absent**: the run then takes the limits of the
/// configuration. A body that is there and is not a document is a `400`.
async fn the_parameters(request: axum::extract::Request<Body>) -> Result<SyncParameters, Failure> {
    let bytes = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BYTES)
        .await
        .map_err(|_| Failure::bad_request("the body could not be read"))?;
    if bytes.is_empty() {
        return Ok(SyncParameters::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::bad_request("the body is not a JSON document"))
}

/// The engine of the synchronization.
async fn synchronize(
    state: &AppState,
    context: &VerifiedContext,
    plane: &Plane,
    max_pages: usize,
    limit: usize,
) -> Result<(SyncReport, Vec<String>), Failure> {
    let (reader, _) = the_catalog(state)?;
    let account = context.account().as_str();
    let repository = the_mirror_repository(state, context).await?;
    let (mut mirror_state, mut state_digest) =
        the_state(state, reader.as_ref(), account, &plane.upstream.id).await?;

    let resumed_from = mirror_state.cursor.clone();
    let asked_since = mirror_state.updated_since;
    let mut cursor = mirror_state.cursor.clone();
    let mut seen_watermark: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut pending: Vec<String> = Vec::new();
    let mut report = SyncReport {
        upstream_id: plane.upstream.id.clone(),
        pages: 0,
        records: 0,
        created: 0,
        unchanged: 0,
        retired: 0,
        refused: 0,
        conflicts: 0,
        completed: false,
        resumed_from: resumed_from.clone(),
        next_cursor: None,
        updated_since: asked_since,
        watermark: None,
        observed_watermark: None,
    };

    for _ in 0..max_pages {
        let url = plane
            .the_listing(cursor.as_deref(), asked_since, limit)
            .map_err(|_| {
                Failure::unavailable(
                    "the path of the listing is outside the scopes of the configured upstream",
                )
            })?;
        let answer = the_page_of(plane, url).await?;
        let (page, refused) = mirror::the_page(&answer).map_err(|_| {
            Failure::bad_gateway("the answer of the upstream is not a listing of the contract")
        })?;
        report.pages += 1;
        report.records += page.entries.len();
        report.refused += refused;

        for entry in &page.entries {
            let (outcome, waiting) = the_entry(state, context, &repository, entry, plane).await?;
            if outcome.created {
                report.created += 1;
            }
            if outcome.unchanged {
                report.unchanged += 1;
            }
            if outcome.retired {
                report.retired += 1;
            }
            if outcome.conflict {
                report.conflicts += 1;
            }
            if let Some(waiting) = waiting {
                pending.push(waiting);
            }
        }

        let seen = page
            .entries
            .iter()
            .map(|entry| entry.updated_at.or(entry.published_at));
        if let Some(candidate) = mirror::the_watermark(None, seen)
            && seen_watermark.is_none_or(|current| candidate > current)
        {
            seen_watermark = Some(candidate);
        }

        match page.next_cursor.clone() {
            Some(next) => {
                cursor = Some(next);
            }
            None => {
                report.completed = true;
                cursor = None;
                break;
            }
        }
    }

    // The state separates what is **confirmed** from what is merely
    // **observed**:
    //
    // - the confirmed filter (`updated_since`) only moves when the run
    //   **completed**: a run that stops at its limit keeps the filter of
    //   the next run, and the upstream's `updated_since` is what makes a
    //   retirement visible instead of lost;
    // - the checkpoint (`observed_since`) is what **any** run observed,
    //   committed whether the run completed or not. A run cut at its
    //   limit has already seen moments of the upstream, and the run that
    //   resumes reads the **rest** of the listing — the pages the cut run
    //   read are not read again — so those moments only survive in the
    //   checkpoint. Without it, the completed run that resumes leaves
    //   behind a filter below what a previous run already saw, and the
    //   run that follows asks the upstream for what another run read
    //   before it.
    let observed =
        mirror::the_watermark(mirror_state.observed_since, std::iter::once(seen_watermark));
    let committed = if report.completed {
        mirror::the_watermark(mirror_state.updated_since, std::iter::once(observed))
    } else {
        mirror_state.updated_since
    };
    report.next_cursor = cursor.clone();
    report.watermark = committed;
    report.observed_watermark = observed;

    // The commit of the state is **conditional**: the run read the state
    // at a digest, and its write only lands while the pointer still
    // points there. When another run committed in between — two runs
    // overlapping on the same upstream — the one that went last decides
    // what survives: a run that completed keeps the **greatest**
    // watermark and clears the cursor a partial run left behind, and a
    // run cut at its limit leaves the cursor and the watermark of the run
    // that beat it where they are. Either way the watermark never moves
    // backwards, because a run that asks the upstream with an older
    // moment asks for less than what another run already saw.
    let proposal = MirrorState {
        upstream_id: plane.upstream.id.clone(),
        cursor: cursor.clone(),
        updated_since: committed,
        observed_since: observed,
        last_run_at: Some(state.identity.now()),
        last_report: Some(report.clone()),
    };
    let mut merged = proposal.clone();
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        if merged == mirror_state && state_digest.is_some() {
            // The state of the run that beat this one already says what
            // this one would say: writing it again is the same thing,
            // said twice.
            break;
        }
        let precondition = the_precondition_of(state_digest.as_ref());
        match write_the_state(state, &repository, &merged, Some(precondition)).await {
            Ok(()) => break,
            Err(CatalogError::PreconditionFailed { .. }) if attempt < MAX_WRITE_ATTEMPTS => {
                let (fresh, digest) =
                    the_state(state, reader.as_ref(), account, &plane.upstream.id).await?;
                mirror_state = fresh;
                state_digest = digest;
                merged = if report.completed {
                    mirror::the_surviving_state(&mirror_state, &proposal)
                } else {
                    // This run stopped at its limit: the run that beat it
                    // went further, and there is nothing of its own left
                    // to add.
                    mirror_state.clone()
                };
            }
            Err(error) => return Err(the_write_error(&error)),
        }
    }

    // The answer says what the run **left behind**: when its commit lost
    // the race, what is left is the state of the run that won, and the
    // cursor, the watermark and the checkpoint of the answer are the ones
    // of that state — not the ones this run carried and did not land.
    report.watermark = merged.updated_since;
    report.observed_watermark = merged.observed_since;
    report.next_cursor = merged.cursor;

    Ok((report, pending))
}

/// What the synchronization did with one record of the upstream.
///
/// The counters are **independent**: a descriptor that the upstream
/// declares retired is also a descriptor whose copy was written, and the
/// report says the two things.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Outcome {
    /// The copy was written.
    created: bool,
    /// The copy was there and nothing changed.
    unchanged: bool,
    /// The upstream declared the descriptor retired.
    retired: bool,
    /// The manufacturer changed a document that is already there.
    conflict: bool,
}

/// The synchronization of one record of the upstream.
async fn the_entry(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    entry: &mirror::UpstreamEntry,
    plane: &Plane,
) -> Result<(Outcome, Option<String>), Failure> {
    let account = context.account().as_str();
    let parsed = mcp::ServerName::parse(&entry.name).map_err(|error| {
        Failure::bad_request(format!("the name of the server is not valid: {error}"))
    })?;

    // The document of the manufacturer, **verbatim**: the canonical bytes
    // are the bytes that are stored, and their digest is the digest of the
    // manufacturer.
    let canonical = mcp::canonical_bytes(&entry.document);
    let digest = ContentDigest::of_bytes(&canonical);
    let document_path = mirror::document_path(parsed.namespace(), parsed.name(), &entry.version);

    let (reader, writer) = the_catalog(state)?;
    let stored = reader
        .asset(account, &repository.repo_key, &document_path)
        .await
        .ok();
    let verdict = mirror::the_verdict(
        stored.as_ref().map(|asset| asset.digest.value.as_str()),
        digest.value.as_str(),
    );
    if verdict == mirror::Verdict::Conflict {
        // The manufacturer does not rewrite what it published, and neither
        // does the mirror.
        return Ok((
            Outcome {
                conflict: true,
                ..Outcome::default()
            },
            None,
        ));
    }
    if verdict == mirror::Verdict::Create {
        write_the_content(state, account, &canonical, digest.clone())
            .await
            .map_err(|error| the_catalog_error(&error))?;
        // The document of the manufacturer goes under **the coordinates of
        // the descriptor** (`name` at `version`): it is immutable — the
        // verdict above refuses to rewrite it — and the catalog's row of
        // version at those coordinates is exactly its immutability, written
        // down.
        let publication = Publication {
            repository: repository.repo_key.clone(),
            asset_path: document_path.clone(),
            coordinates: PackageCoordinates {
                package_name: entry.name.clone(),
                package_version: entry.version.clone(),
            },
            digest: digest.clone(),
            size_bytes: canonical.len() as u64,
            tags: Vec::new(),
            actor: context.principal().subject().as_str().to_string(),
            correlation_id: String::new(),
            overwrite: false,
            precondition: None,
            subject: None,
        };
        if let Err(error) = writer.publish(account, publication).await {
            // Two runs that overlap can both see the document missing and
            // both try to write it. The loser loses to **the same
            // content**: the document of the manufacturer does not
            // change, so a stored document with this very digest is a
            // race won by an equal, and not a conflict. Any other failure
            // stands.
            let won_by_an_equal = matches!(
                error,
                CatalogError::Conflict { .. } | CatalogError::PreconditionFailed { .. }
            ) && reader
                .asset(account, &repository.repo_key, &document_path)
                .await
                .map(|asset| asset.digest == digest)
                .unwrap_or(false);
            if !won_by_an_equal {
                return Err(the_catalog_error(&error));
            }
        }
    }

    // The record: the provenance, the revision and the state of the
    // packages. The revision of the record that is already there is kept:
    // the synchronization does not approve anything.
    let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &entry.version);
    let mut stored = the_record_with_digest(state, reader.as_ref(), account, &record_path).await?;
    let packages = the_packages(state, context, &entry.document).await;
    let now = state.identity.now();
    let mut record = MirrorRecord {
        name: entry.name.clone(),
        version: entry.version.clone(),
        provenance: Provenance {
            upstream_id: plane.upstream.id.clone(),
            upstream_base: plane.upstream.base.to_string(),
            status: entry.status,
            status_message: entry.status_message.clone(),
            published_at: entry.published_at,
            is_latest: entry.is_latest,
            upstream_updated_at: entry.updated_at,
            retrieved_at: now,
            document_digest: digest.value.clone(),
        },
        approval: stored
            .as_ref()
            .map(|(record, _)| record.approval.clone())
            .unwrap_or_default(),
        packages,
        valid_until: Some(now + chrono::Duration::from_std(plane.ttl).unwrap_or_default()),
    };

    // The **revision of the manufacturer** decides whether this reading is
    // worth writing over the one the record already holds. The upstream
    // can answer from a replica that lags behind: a listing read just now
    // can still carry an **older** revision than the one the record keeps,
    // and writing it would mask the newer story — a retirement the mirror
    // already knows about behind an `active` again. A reading that carries
    // an older revision keeps the stored provenance and packages and only
    // renews what is this deployment's own: the moment of the reading and
    // the validity. The approval is untouched either way — the revision of
    // the record is the review's authority, and the synchronization does
    // not decide it.
    if let Some((stored_record, _)) = &stored
        && mirror::the_newer_revision(&stored_record.provenance, &record.provenance)
    {
        record.provenance = stored_record.provenance.clone();
        record.packages = stored_record.packages.clone();
    }

    // The write of the record is **conditional**: it carries the digest
    // the writer read, and the catalog only moves the pointer while it
    // still points there. When a decision of the review — or the refresh
    // of another overlapping run — lands in between, the newest one
    // wins: the writer re-reads the record, keeps **its** approval, and
    // writes only what is still worth writing. This is the rule that
    // keeps a revocation from coming back to life under a
    // synchronization that read the approval before the revocation
    // landed.
    let mut written = false;
    let mut unchanged = false;
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        let worth_writing = match &stored {
            None => true,
            Some((stored_record, _)) => {
                !the_same_substance(stored_record, &record) || !stored_record.is_fresh(now)
            }
        };
        if !worth_writing {
            unchanged = true;
            break;
        }
        let precondition = the_precondition_of(stored.as_ref().map(|(_, digest)| digest));
        match write_the_record(state, repository, &record, Some(precondition)).await {
            Ok(()) => {
                written = true;
                break;
            }
            Err(CatalogError::PreconditionFailed { .. }) if attempt < MAX_WRITE_ATTEMPTS => {
                stored =
                    the_record_with_digest(state, reader.as_ref(), account, &record_path).await?;
                // What landed in between decides what the retry says:
                //
                // - the revision always wins: the approval on the fresh
                //   record is the one the retry carries;
                // - the manufacturer wins with its **newest** revision:
                //   the freshness of a reading is the moment of the last
                //   movement the upstream declared in it, conserved in the
                //   provenance — not the local moment each record was
                //   built at. If the writer that beat this one carries a
                //   newer revision of the upstream, the retry adopts its
                //   provenance whole — a retirement the winner saw must
                //   not be masked by the listing this run read before it,
                //   even when this run built its record later. When this
                //   run carries the newer revision — it may have read a
                //   listing the other one answered from a replica that
                //   lagged — its own provenance stands, and the retry
                //   writes it.
                let Some((fresh, _)) = &stored else {
                    continue;
                };
                record.approval = fresh.approval.clone();
                if mirror::the_newer_revision(&fresh.provenance, &record.provenance) {
                    record.provenance = fresh.provenance.clone();
                    record.packages = fresh.packages.clone();
                }
            }
            Err(error) => return Err(the_write_error(&error)),
        }
    }

    let outcome = Outcome {
        created: written,
        unchanged,
        retired: entry.status == UpstreamStatus::Deleted,
        conflict: false,
    };
    // The worklist of the reviewer: a descriptor that nobody approved yet
    // is not in the private listing, and the reviewer needs to know that
    // it is there.
    let waiting = match &record.approval {
        Approval::Pending => Some(format!("{}:{}", entry.name, entry.version)),
        _ => None,
    };
    Ok((outcome, waiting))
}

/// Whether two records say the same thing, apart from when they were read.
///
/// The retrieval moment and the validity move with every run, and they are
/// not what the record **says**: what it says is the provenance of the
/// manufacturer — its last movement included, conserved as the revision —
/// the revision of the review and the state of the packages.
fn the_same_substance(one: &MirrorRecord, other: &MirrorRecord) -> bool {
    one.name == other.name
        && one.version == other.version
        && one.approval == other.approval
        && one.packages == other.packages
        && one.provenance.upstream_id == other.provenance.upstream_id
        && one.provenance.document_digest == other.provenance.document_digest
        && one.provenance.status == other.provenance.status
        && one.provenance.status_message == other.provenance.status_message
        && one.provenance.published_at == other.provenance.published_at
        && one.provenance.is_latest == other.provenance.is_latest
        && one.provenance.upstream_updated_at == other.provenance.upstream_updated_at
}

/// The packages of a mirrored descriptor, and what this deployment can do
/// with them.
///
/// The resolution is the one of the registry: a package that this
/// deployment hosts is **hosted**, with its repository and its digest; a
/// package that lives elsewhere is a **reference**, and this deployment
/// either has a mirror of that ecosystem or it has not.
async fn the_packages(
    state: &AppState,
    context: &VerifiedContext,
    document: &Value,
) -> Vec<PackageLink> {
    let Some(descriptor) = mcp::Descriptor::of(document) else {
        return Vec::new();
    };
    let resolution = the_resolution(state, context, &descriptor).await.ok();
    let repositories = the_repositories(state, context).await;
    let offline = state.mirror.as_ref().is_none_or(|plane| plane.is_offline());
    descriptor
        .packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let verdict = resolution
                .as_ref()
                .and_then(|resolution| resolution.packages.get(index).cloned());
            let state = match verdict {
                Some(verdict) => match &verdict.hosting {
                    mcp::Hosting::Hosted { repository, digest } => PackageState::Hosted {
                        repository: repository.clone(),
                        digest: digest.clone(),
                    },
                    mcp::Hosting::External => the_mirrorable(package, repositories.as_slice()),
                },
                None => PackageState::NotVendored,
            };
            // A deployment that cannot reach the upstream does not promise
            // the bytes: the descriptor is there and the package is not.
            let state = match state {
                PackageState::Mirrorable { .. } if offline => PackageState::NotReadyOffline,
                other => other,
            };
            PackageLink {
                registry_type: package.registry_type.clone(),
                identifier: package.identifier.clone(),
                version: package.version.clone(),
                file_sha256: package.file_sha256.clone(),
                registry_base_url: package.registry_base_url.clone(),
                state,
            }
        })
        .collect()
}

/// The mirror of this deployment for the ecosystem of a package, if it has
/// one.
fn the_mirrorable(package: &mcp::Package, repositories: &[RepositoryDescriptor]) -> PackageState {
    let Some(format) = mcp::the_format_of(&package.registry_type) else {
        return PackageState::NotVendored;
    };
    let Some(repository) = repositories
        .iter()
        .find(|repository| repository.format == format && repository.mode == RepositoryMode::Proxy)
    else {
        return PackageState::NotVendored;
    };
    PackageState::Mirrorable {
        repository: repository.repo_key.clone(),
        format: format.as_str().to_string(),
        path: the_path_in_the_mirror(package, format),
    }
}

/// The path of a package in the mirror of the deployment, when it can be
/// computed without asking anybody.
///
/// The npm surface serves the tarball of a package at a path that its own
/// grammar knows, and the OCI surface serves the manifest of an image at
/// another one. The others (PyPI names its files with the index of the
/// project, and a raw bundle is an address) do not have a path that can be
/// computed here, and the mirror says so instead of inventing one.
fn the_path_in_the_mirror(package: &mcp::Package, format: RepositoryFormat) -> Option<String> {
    match format {
        RepositoryFormat::Npm => {
            let name = hodei_catalog::npm::PackageName::parse(&package.identifier, false).ok()?;
            let version = package.version.as_deref()?;
            Some(name.tarball_path(version))
        }
        RepositoryFormat::Oci => {
            let version = package.version.as_deref()?;
            Some(format!("manifests/{version}"))
        }
        _ => None,
    }
}

/// The repositories of the account.
async fn the_repositories(
    state: &AppState,
    context: &VerifiedContext,
) -> Vec<RepositoryDescriptor> {
    let Some(search) = state.catalog_search.as_ref() else {
        return Vec::new();
    };
    search
        .repositories(context.account().as_str())
        .await
        .unwrap_or_default()
}

/// The page of the upstream, read through the egress client.
async fn the_page_of(plane: &Plane, url: url::Url) -> Result<Value, Failure> {
    let mut opened = match plane
        .fetcher
        .open_conditional_at(&plane.upstream, url, Some("application/json"), None)
        .await
    {
        Ok(crate::proxy::fetch::Fetched::Content(opened)) => *opened,
        Ok(crate::proxy::fetch::Fetched::NotModified(_)) => {
            return Err(Failure::bad_gateway(
                "the upstream answered that it did not change, and no validator was sent",
            ));
        }
        Ok(crate::proxy::fetch::Fetched::Unauthorized { .. }) => {
            return Err(Failure::bad_gateway(
                "the upstream asks for a credential that the deployment cannot give",
            ));
        }
        Err(error) => {
            return Err(Failure::bad_gateway(format!(
                "the upstream could not be read: {error}"
            )));
        }
    };
    let budget = plane.upstream.max_bytes.unwrap_or(u64::MAX);
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = opened.chunk().await.map_err(|error| {
        Failure::bad_gateway(format!("the answer of the upstream was cut short: {error}"))
    })? {
        if bytes.len() as u64 + chunk.len() as u64 > budget {
            return Err(Failure::bad_gateway(
                "the answer of the upstream is larger than the mirror admits",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::bad_gateway("the answer of the upstream is not a JSON document"))
}

// ---------------------------------------------------------------------------
// The revision
// ---------------------------------------------------------------------------

/// `PUT /api/v1/mcp/mirror/descriptors/{name}/versions/{version}`
///
/// The revision of a mirrored descriptor: somebody approves it, or revokes
/// the approval.
///
/// The synchronization does **not** approve anything: a descriptor that
/// has just been read is **pending**, and the private listing does not show
/// it until somebody approves it.
pub async fn review(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    path: Result<Path<(String, String)>, PathRejection>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Json<Value>, Failure> {
    let Path((name, version)) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();

    let parsed = mcp::ServerName::parse(&name).map_err(|error| {
        Failure::bad_request(format!("the name of the server is not valid: {error}"))
    })?;
    if !mcp::version_is_sane(&version) {
        return Err(Failure::bad_request(
            "the version of the path is not a version and not a range",
        ));
    }
    let (decision, reason, expected_digest) = the_decision(request).await?;
    let (reader, _) = the_catalog(&state)?;
    let Some(repository) = the_mirror_repository_of(&state, &context).await? else {
        return Err(Failure::not_found("there is no such mirrored descriptor"));
    };
    let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &version);
    let Some((mut record, mut digest)) =
        the_record_with_digest(&state, reader.as_ref(), &account, &record_path).await?
    else {
        return Err(Failure::not_found("there is no such mirrored descriptor"));
    };
    let reviewed = record.name.clone();
    let now = state.identity.now();

    // The revision is a **conditional** write too: it carries the digest
    // of the record it read, and if a synchronization moved the record in
    // between — renewing its validity, with the approval it had already
    // read — the revision reads it again and decides **again**: its
    // decision is the newest one, and it lands on the record as it is
    // now, not on the one it met first.
    //
    // A decision that loses its race past every attempt stands down with
    // a `409`, and it leaves the same kind of trace a failed run of the
    // synchronization leaves: an administrative act that did not land is
    // exactly what the trail is for.
    let mut attempts = 0usize;
    let revision: Result<(), Failure> = loop {
        attempts += 1;
        // The decision is bound to the digest the reviewer inspected, at
        // every attempt: a synchronization that moved the document between
        // the inspection and the write makes this record a different one,
        // and the decision refuses it instead of landing on what was never
        // inspected.
        if let Some(inspected) = &expected_digest
            && record.provenance.document_digest != *inspected
        {
            break Err(Failure::conflict(format!(
                "the digest of the descriptor is not the one inspected: the record carries {}, the decision was bound to {inspected}",
                record.provenance.document_digest
            )));
        }
        match decision {
            Decision::Approve => record.approval.approve(&actor, now),
            Decision::Revoke => record.approval.revoke(&actor, now, reason.as_deref()),
        }
        let precondition = Precondition::Present(vec![digest.clone()]);
        match write_the_record(&state, &repository, &record, Some(precondition)).await {
            Ok(()) => break Ok(()),
            Err(CatalogError::PreconditionFailed { .. }) if attempts < MAX_WRITE_ATTEMPTS => {
                let Some((fresh, fresh_digest)) =
                    the_record_with_digest(&state, reader.as_ref(), &account, &record_path).await?
                else {
                    break Err(Failure::not_found("there is no such mirrored descriptor"));
                };
                record = fresh;
                digest = fresh_digest;
            }
            Err(error) => break Err(the_write_error(&error)),
        }
    };
    match revision {
        Ok(()) => {}
        Err(failure) => {
            record_audit(
                &state,
                &actor,
                &account,
                "mcp.mirror.review",
                reviewed.as_str(),
                AuditResult::Denied,
                &correlation,
            );
            return Err(failure);
        }
    }
    record_audit(
        &state,
        &actor,
        &account,
        "mcp.mirror.review",
        record.name.as_str(),
        AuditResult::Allowed,
        &correlation,
    );
    Ok(Json(json!({ "record": the_record_view(&record, now) })))
}

/// The decision of a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Approve,
    Revoke,
}

/// The decision of a revision, as it arrives.
async fn the_decision(
    request: axum::extract::Request<Body>,
) -> Result<(Decision, Option<String>, Option<String>), Failure> {
    let bytes = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BYTES)
        .await
        .map_err(|_| Failure::bad_request("the body could not be read"))?;
    let parsed: ReviewRequest = serde_json::from_slice(&bytes)
        .map_err(|_| Failure::bad_request("the body is not a document of a revision"))?;
    let reason = parsed.reason.filter(|reason| !reason.trim().is_empty());
    let digest = parsed
        .expected_digest
        .map(|digest| digest.trim().to_string())
        .filter(|digest| !digest.is_empty());
    match parsed.decision.as_str() {
        "approve" => Ok((Decision::Approve, reason, digest)),
        "revoke" => Ok((Decision::Revoke, reason, digest)),
        other => Err(Failure::bad_request(format!(
            "the decision {other:?} is not one of the two of the revision"
        ))),
    }
}

// ---------------------------------------------------------------------------
// The reading
// ---------------------------------------------------------------------------

/// `GET /api/v1/mcp/mirror/descriptors`
///
/// The review queue of the mirror: the descriptors that wait for a decision,
/// with their full detail for the inspection that a decision is bound to.
///
/// The private listing (`/mcp/mirror/servers`) answers with what is
/// **approved**; this one answers with what is **pending** — the worklist
/// the review acts on. A descriptor nobody approved is not in the private
/// listing, and a reviewer that cannot see it cannot decide on it.
#[utoipa::path(
    get,
    path = "/api/v1/mcp/mirror/descriptors",
    operation_id = "list_mirror_descriptors",
    tag = "mcp-mirror-review",
    summary = "La cola de descriptores pendientes de revisión del espejo MCP",
    description = "Operación administrativa: requiere Bearer verificado y el permiso Cedar de la superficie administrativa sobre la ruta. Responde los descriptores del espejo de la cuenta cuyo estado de revisión es pending, con su detalle completo para la inspección previa a la decisión: nombre y versión (la identidad), procedencia (upstream, estado declarado por el fabricante, momentos, digest del documento), revisión, estado de los paquetes, validez y el documento del fabricante, verbatim. La cola muestra también lo que el upstream retiró y lo que su validez venció: el revisor decide con lo que hay, no con lo que sirve el listado privado. Paginada por identidad (name:version) con limit y cursor, y acotada por un presupuesto de filas examinadas. Una fila cuya identidad no cuadra con su registro no se sirve a medias: el espejo declara que no concuerda. El cuerpo de los fallos es un problema JSON (application/problem+json) construido en el handler.",
    security(("bearer_auth" = [])),
    params(
        ("limit" = Option<String>, Query, description = "Cuántos descriptores trae la página."),
        ("cursor" = Option<String>, Query, description = "La identidad que la página empieza detrás de, como la nombró el metadata de la página anterior (name:version).")
    ),
    responses(
        (status = 200, description = "La cola de los pendientes, en el orden de su identidad. Cada entrada lleva name, version, provenance (upstream_id, upstream_base, status, status_message, published_at, is_latest, updated_at, retrieved_at, document_digest), approval, packages, valid_until, fresh y document (el documento del fabricante, verbatim). metadata lleva count y nextCursor cuando la cola continúa.", body = Object, content_type = "application/json"),
        (status = 400, description = "El limit no es un número dentro de su rango o el cursor no es un cursor de este espejo; problema JSON.", body = Object, content_type = "application/problem+json"),
        (status = 503, description = "El catálogo, el almacén de contenido o la autorización no están disponibles, o el espejo no concuerda con sus registros; problema JSON.", body = Object, content_type = "application/problem+json")
    )
)]
pub async fn list_descriptors(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    query: Result<Query<MirrorParameters>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let _ = headers;
    let Query(parameters) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let limit = the_limit(parameters.limit.as_deref())?;
    // The cursor is read **before** anything is served, exactly as the
    // private listing reads it: the cursor is the identity, and a page that
    // follows it starts where the page before stopped.
    let mut after = match parameters.cursor.as_deref() {
        None | Some("") => None,
        Some(text) => {
            let cursor = mcp::Cursor::parse(text)
                .ok_or_else(|| Failure::bad_request("the cursor is not a cursor of this mirror"))?;
            Some((cursor.name, cursor.version))
        }
    };
    let Some(repository) = the_mirror_repository_of(&state, &context).await? else {
        return Ok(Json(json!({ "descriptors": [], "metadata": { "count": 0 } })));
    };
    let (reader, _) = the_catalog(&state)?;
    let account = context.account().as_str();
    let now = state.identity.now();
    // The request pays a **budget of examined rows**, like the private
    // listing does: a mirror flooded with rows that are not pending cannot
    // make one request read the whole mirror. The walk cuts at the frontier
    // the window names, and the cursor keeps the rest reachable.
    let budget = crate::handlers::mcp::the_walk_budget(limit);
    let mut examined = 0usize;
    let mut descriptors = Vec::new();
    let mut last_served: Option<(String, String)> = None;
    let mut continuation: Option<(String, String)> = None;
    loop {
        let page = reader
            .assets_page(
                account,
                &repository.repo_key,
                mirror::THE_DOCUMENTS_PREFIX,
                after
                    .as_ref()
                    .map(|(name, version)| (name.as_str(), version.as_str())),
                limit - descriptors.len(),
            )
            .await
            .map_err(|error| the_catalog_error(&error))?;
        examined += page.items.len();
        for asset in page.items {
            after = Some((
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            ));
            let Some((name, version)) = mirror::the_document_at(&asset.asset_path) else {
                continue;
            };
            if name != asset.coordinates.package_name
                || version != asset.coordinates.package_version
            {
                continue;
            }
            let parsed = mcp::ServerName::parse(&name).map_err(|_| the_divergent_identity())?;
            let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &version);
            let Some(record) =
                the_record(&state, reader.as_ref(), account, &record_path).await?
            else {
                continue;
            };
            if record.name != name || record.version != version {
                continue;
            }
            if record.provenance.document_digest != asset.digest.value {
                return Err(the_divergent_identity());
            }
            // The worklist is the **pending** one: an approved descriptor is
            // in the private listing, a revoked one carries its decision
            // already. Only what waits for a decision is inspected here.
            if !matches!(record.approval, Approval::Pending) {
                continue;
            }
            let document = the_document(&state, &record.provenance.document_digest).await?;
            let mut entry = the_record_view(&record, now);
            entry["document"] = document;
            descriptors.push(entry);
            last_served = Some((record.name.clone(), record.version.clone()));
            if descriptors.len() == limit {
                break;
            }
        }
        if descriptors.len() == limit {
            if page.more {
                continuation = last_served.clone();
            }
            break;
        }
        // The budget is spent before the page is full: the walk cuts, and
        // the cursor it names is the frontier the window leaves — the
        // identity of the last row it examined, served or not.
        if examined >= budget && page.more {
            continuation = after.clone();
            break;
        }
        if !page.more {
            break;
        }
    }
    let mut metadata = json!({ "count": descriptors.len() });
    if let Some((name, version)) = continuation {
        metadata["nextCursor"] = Value::String(mcp::Cursor::of(&name, &version).as_str());
    }
    Ok(Json(json!({
        "descriptors": descriptors,
        "metadata": metadata,
    })))
}

/// `GET /api/v1/mcp/mirror/servers`
///
/// The listing of the mirrored descriptors of the account.
///
/// It applies the **approval**: a descriptor that nobody approved is not in
/// it, and a descriptor that the upstream retired is not in it either.
pub async fn list_servers(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<MirrorParameters>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let Query(parameters) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let limit = the_limit(parameters.limit.as_deref())?;
    // The cursor is read **before** anything is served and the permission
    // is decided **before** anything is read: a name that is not to be
    // served does not come back, not even through the cursor of a page.
    let after = match parameters.cursor.as_deref() {
        None | Some("") => None,
        Some(text) => {
            let cursor = mcp::Cursor::parse(text)
                .ok_or_else(|| Failure::bad_request("the cursor is not a cursor of this mirror"))?;
            Some((cursor.name, cursor.version))
        }
    };
    let Some(repository) = the_mirror_repository_of(&state, &context).await? else {
        return Ok(Json(json!({ "servers": [], "metadata": { "count": 0 } })));
    };
    the_permission(&state, &context, &repository)?;
    // The page: the servable records that follow the identity, one window
    // of the catalog at a time. The catalog is asked for what the page is
    // missing, never for the whole mirror — and the request pays a
    // **budget of examined rows**: a mirror flooded with rows that are not
    // servable cannot make one request read the whole mirror. When the
    // budget is spent before the page is full, the walk cuts at the
    // frontier the window names and the cursor keeps the rest reachable,
    // request by request.
    let now = state.identity.now();
    let budget = crate::handlers::mcp::the_walk_budget(limit);
    let mut examined = 0usize;
    let mut servers = Vec::new();
    let mut last_served: Option<(String, String)> = None;
    let mut continuation: Option<(String, String)> = None;
    let mut after = after;
    loop {
        let window = the_window(
            &state,
            &context,
            &repository,
            after.clone(),
            limit - servers.len(),
            crate::handlers::mcp::the_walk_budget(limit - servers.len()),
        )
        .await?;
        examined += window.examined;
        let mut consumed = 0usize;
        for record in &window.records {
            consumed += 1;
            servers.push(the_record_view(record, now));
            last_served = Some((record.name.clone(), record.version.clone()));
            if servers.len() == limit {
                break;
            }
        }
        if consumed < window.records.len() {
            continuation = last_served.clone();
            break;
        }
        if servers.len() == limit {
            if window.more {
                continuation = last_served.clone();
            }
            break;
        }
        // The budget is spent before the page is full: the walk cuts, and
        // the cursor it names is the frontier the window leaves — the
        // identity of the last row it examined, served or not. The page
        // that follows it starts strictly behind that identity, so the
        // walk across requests neither repeats nor skips a row.
        if examined >= budget && window.more {
            continuation = window.after.clone();
            break;
        }
        after = window.after.clone();
        if !window.more {
            break;
        }
    }
    let mut metadata = json!({ "count": servers.len() });
    if let Some((name, version)) = continuation {
        metadata["nextCursor"] = Value::String(mcp::Cursor::of(&name, &version).as_str());
    }
    Ok(Json(json!({
        "servers": servers,
        "metadata": metadata,
    })))
}

/// `GET /api/v1/mcp/mirror/servers/{name}/versions/{version}`
///
/// One mirrored descriptor: the document of the manufacturer, its
/// provenance, its revision and the state of its packages.
pub async fn get_server_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<Value>, Failure> {
    let Path((name, version)) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let parsed = mcp::ServerName::parse(&name).map_err(|error| {
        Failure::bad_request(format!("the name of the server is not valid: {error}"))
    })?;
    let Some(repository) = the_mirror_repository_of(&state, &context).await? else {
        return Err(Failure::not_found("there is no such mirrored descriptor"));
    };
    the_permission(&state, &context, &repository)?;
    let (reader, _) = the_catalog(&state)?;
    let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &version);
    let Some(record) = the_record(
        &state,
        reader.as_ref(),
        context.account().as_str(),
        &record_path,
    )
    .await?
    else {
        return Err(Failure::not_found("there is no such mirrored descriptor"));
    };
    let now = state.identity.now();
    if !record.is_servable(now) {
        return Err(Failure::not_found("there is no such mirrored descriptor"));
    }
    let document = the_document(&state, &record.provenance.document_digest).await?;
    Ok(Json(json!({
        "server": document,
        "record": the_record_view(&record, now),
    })))
}

/// The view of a record, as the surface serves it.
fn the_record_view(record: &MirrorRecord, now: chrono::DateTime<chrono::Utc>) -> Value {
    json!({
        "name": record.name,
        "version": record.version,
        "provenance": {
            "upstream_id": record.provenance.upstream_id,
            "upstream_base": record.provenance.upstream_base,
            "status": record.provenance.status.as_str(),
            "status_message": record.provenance.status_message,
            "published_at": record.provenance.published_at.map(|moment| moment.to_rfc3339()),
            "is_latest": record.provenance.is_latest,
            "updated_at": record.provenance.upstream_updated_at.map(|moment| moment.to_rfc3339()),
            "retrieved_at": record.provenance.retrieved_at.to_rfc3339(),
            "document_digest": record.provenance.document_digest,
        },
        "approval": record.approval,
        "packages": record.packages,
        "valid_until": record.valid_until.map(|moment| moment.to_rfc3339()),
        "fresh": record.is_fresh(now),
    })
}

/// The number of descriptors a page brings.
fn the_limit(text: Option<&str>) -> Result<usize, Failure> {
    match text {
        None => Ok(mirror::DEFAULT_PAGE_LIMIT),
        Some(text) => {
            let parsed: usize = text
                .trim()
                .parse()
                .map_err(|_| Failure::bad_request("the limit is not a number"))?;
            if parsed == 0 || parsed > mirror::MAX_PAGE_LIMIT {
                return Err(Failure::bad_request(format!(
                    "the limit must be between 1 and {}",
                    mirror::MAX_PAGE_LIMIT
                )));
            }
            Ok(parsed)
        }
    }
}

// ---------------------------------------------------------------------------
// The catalog of the mirror
// ---------------------------------------------------------------------------

/// The catalog of the deployment: the reader and the writer.
type TheCatalog = (Arc<dyn CatalogReader>, Arc<dyn CatalogWriter>);

/// The catalog of the deployment.
fn the_catalog(state: &AppState) -> Result<TheCatalog, Failure> {
    match (&state.catalog_reader, &state.catalog_writer) {
        (Some(reader), Some(writer)) => Ok((reader.clone(), writer.clone())),
        _ => Err(Failure::unavailable(
            "the catalog is not configured in this deployment",
        )),
    }
}

fn the_catalog_error(error: &CatalogError) -> Failure {
    match error {
        CatalogError::Missing { .. } => Failure::not_found("there is nothing there"),
        CatalogError::Denied { .. } => Failure::forbidden("the permission was denied"),
        CatalogError::Conflict { .. } => Failure::conflict("the path already holds a version"),
        CatalogError::Unavailable { .. } => Failure::unavailable("the catalog cannot be read"),
        _ => Failure::unavailable("the catalog cannot be read"),
    }
}

/// The precondition a conditional write of the mirror demands: the
/// pointer has to be exactly where the writer read it, or — when the
/// writer read nothing — the path has to be exactly empty.
fn the_precondition_of(digest: Option<&ContentDigest>) -> Precondition {
    match digest {
        Some(digest) => Precondition::Present(vec![digest.clone()]),
        None => Precondition::Absent,
    }
}

/// The failure of a conditional write that could not win its race within
/// its attempts: the mirror moved under the writer too many times, and
/// the writer stands down instead of overwriting whatever keeps beating
/// it.
fn the_write_error(error: &CatalogError) -> Failure {
    match error {
        CatalogError::PreconditionFailed { .. } => {
            Failure::conflict("the mirror moved under this writer too many times; run it again")
        }
        other => the_catalog_error(other),
    }
}

/// The repository of the mirror of the account, if it has one.
async fn the_mirror_repository_of(
    state: &AppState,
    context: &VerifiedContext,
) -> Result<Option<RepositoryDescriptor>, Failure> {
    let (reader, _) = the_catalog(state)?;
    match reader
        .repository(context.account().as_str(), mirror::MIRROR_REPOSITORY_KEY)
        .await
    {
        Ok(repository) if repository.format == RepositoryFormat::Raw => Ok(Some(repository)),
        Ok(_) => Ok(None),
        Err(CatalogError::Missing { .. }) | Err(CatalogError::Denied { .. }) => Ok(None),
        Err(_) => Err(Failure::unavailable("the catalog cannot be read")),
    }
}

/// The repository of the mirror of the account, created when it does not
/// exist.
async fn the_mirror_repository(
    state: &AppState,
    context: &VerifiedContext,
) -> Result<RepositoryDescriptor, Failure> {
    if let Some(repository) = the_mirror_repository_of(state, context).await? {
        return Ok(repository);
    }
    let account = context.account().as_str();
    let hrn = hodei_catalog::repository_hrn(
        "hodei",
        "artifacts",
        DEFAULT_REGION,
        account,
        mirror::MIRROR_REPOSITORY_KEY,
    );
    let outcome = state
        .authorize_resource
        .execute_canonical(context.clone(), crate::actions::create_repository(), &hrn)
        .map_err(|_| Failure::unavailable("the authorization cannot be asked"))?;
    if !outcome.allows_access() {
        return Err(Failure::forbidden(
            "the permission to create the mirror of the account was denied",
        ));
    }
    let now = state.identity.now();
    let descriptor = RepositoryDescriptor {
        hrn,
        account: account.to_string(),
        repo_key: mirror::MIRROR_REPOSITORY_KEY.to_string(),
        format: RepositoryFormat::Raw,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig::new(hodei_catalog::DigestScope::Global),
        created_at: now,
        updated_at: now,
    };
    let (_, writer) = the_catalog(state)?;
    writer
        .create_repository(account, descriptor.clone())
        .await
        .map_err(|error| the_catalog_error(&error))?;
    Ok(descriptor)
}

/// The decision of Cedar over the mirror of the account.
fn the_permission(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<(), Failure> {
    let outcome = state
        .authorize_resource
        .execute_repository(
            context.clone(),
            crate::actions::download_asset(),
            repository,
        )
        .map_err(|_| Failure::unavailable("the authorization cannot be asked"))?;
    match outcome {
        hodei_authz::AuthorizationOutcome::Permit => Ok(()),
        hodei_authz::AuthorizationOutcome::Deny(_) => {
            Err(Failure::forbidden("the permission was denied"))
        }
        hodei_authz::AuthorizationOutcome::Indeterminate(_) => {
            Err(Failure::unavailable("the authorization cannot be asked"))
        }
    }
}

/// One window of the walk of the mirror: the servable records that follow
/// an identity.
pub(crate) struct TheMirrorWindow {
    /// The records of the window, in the order of the identity: the name,
    /// then the version as text.
    pub records: Vec<MirrorRecord>,
    /// The identity to continue behind: the last row the catalog handed,
    /// served or not.
    pub after: Option<(String, String)>,
    /// Whether the catalog may hold more rows behind this window.
    pub more: bool,
    /// The rows of the catalog this window examined, whatever it served:
    /// the number the budget of the request is spent with.
    pub examined: usize,
}

/// The walk of the mirror is over the **documents** of the manufacturer,
/// not over the records: the document of a mirrored descriptor carries the
/// coordinates of the identity (`name` at `version`), while the record
/// travels under companion coordinates addressed by its content. The
/// identity the cursor names is the identity the document rows sort by.
/// For every document row the **record** is read at its exact path: the
/// record is the one that says whether the descriptor is servable, and a
/// document whose record is missing is not a descriptor this mirror
/// promises.
///
/// A row is a document of the mirror when its path **and** its coordinates
/// carry the same identity, the mark only the synchronization sets, and the
/// record it names carries the digest of the very document the row
/// holds: an identity that does not add up is not half-served, it is the
/// same refusal a composition whose records do not agree answers with.
///
/// The allowance is the number of rows the window may examine: the caller
/// decides how many rows this window may spend, so a window that belongs
/// to a member of a group pays the share of the budget of that member and
/// not the whole of it.
pub(crate) async fn the_window(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    after: Option<(String, String)>,
    take: usize,
    allowance: usize,
) -> Result<TheMirrorWindow, Failure> {
    let (reader, _) = the_catalog(state)?;
    let account = context.account().as_str();
    let mut records: Vec<MirrorRecord> = Vec::new();
    let mut after = after;
    let mut more = false;
    let mut examined = 0usize;
    while records.len() < take {
        let page = reader
            .assets_page(
                account,
                &repository.repo_key,
                mirror::THE_DOCUMENTS_PREFIX,
                after
                    .as_ref()
                    .map(|(name, version)| (name.as_str(), version.as_str())),
                take - records.len(),
            )
            .await
            .map_err(|error| the_catalog_error(&error))?;
        let handed = page.items.len();
        examined += handed;
        more = page.more;
        // The rows of the page that carry the mark of a document, in the
        // order the page handed them: the order the records of the window
        // keep.
        let mut documents: Vec<(hodei_catalog::AssetRecord, String, String)> = Vec::new();
        let mut rows_of_name: BTreeMap<String, usize> = BTreeMap::new();
        for asset in page.items {
            after = Some((
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            ));
            let Some((name, version)) = mirror::the_document_at(&asset.asset_path) else {
                continue;
            };
            if name != asset.coordinates.package_name
                || version != asset.coordinates.package_version
            {
                continue;
            }
            *rows_of_name.entry(name.clone()).or_default() += 1;
            documents.push((asset, name, version));
        }
        // The companions of the page, read **grouped**: the documents of
        // one name that land in one window share their records, and the
        // records of one name are one read by the canonical key of the
        // package — not one read of a path per version. A name that holds
        // a single row in the page keeps the exact read of its one
        // companion: grouping one row would not reduce the queries. The
        // cache holds the read itself, not what it found: a name whose
        // companions are all missing is read once, not once per version.
        let mut grouped: BTreeMap<String, Option<BTreeMap<String, MirrorRecord>>> = BTreeMap::new();
        for (asset, name, version) in documents {
            let record = if rows_of_name.get(&name).copied().unwrap_or(0) > 1 {
                let cached = grouped.entry(name.clone()).or_insert(None);
                if cached.is_none() {
                    *cached = Some(
                        the_companions_of_the_name(state, reader.as_ref(), account, &name).await?,
                    );
                }
                cached
                    .as_ref()
                    .and_then(|companions| companions.get(&version))
                    .cloned()
            } else {
                let parsed = mcp::ServerName::parse(&name).map_err(|_| the_divergent_identity())?;
                let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &version);
                the_record(state, reader.as_ref(), account, &record_path).await?
            };
            let Some(record) = record else {
                continue;
            };
            if record.name != name || record.version != version {
                continue;
            }
            let now = state.identity.now();
            if !record.is_servable(now) {
                continue;
            }
            if record.provenance.document_digest != asset.digest.value {
                return Err(the_divergent_identity());
            }
            records.push(record);
            if records.len() == take {
                break;
            }
        }
        if handed == 0 || !more || records.len() == take || examined >= allowance {
            break;
        }
    }
    Ok(TheMirrorWindow {
        records,
        after,
        more,
        examined,
    })
}

/// The companion records of one name, read **grouped**: the rows under the
/// records prefix whose coordinates name the descriptor with the mark of a
/// record (`{name}#record`), reached through the canonical key of the
/// package in one read of the catalog. A record whose bytes cannot be read
/// as a record is no companion, the same refusal the exact read answers
/// with.
///
/// The grouped read is the read of the **listing**: the integrity checks
/// the download path makes on one asset (the version row and the blob
/// reference of the exact path) are not the checks the walk of the listing
/// needs — the record it serves is the one whose identity adds up with the
/// document beside it, and the bytes come from the content store by their
/// own digest.
async fn the_companions_of_the_name(
    state: &AppState,
    reader: &dyn CatalogReader,
    account: &str,
    name: &str,
) -> Result<BTreeMap<String, MirrorRecord>, Failure> {
    let assets = reader
        .assets_of_package(
            account,
            mirror::MIRROR_REPOSITORY_KEY,
            mirror::THE_RECORDS_PREFIX,
            &format!("{name}#record"),
        )
        .await
        .map_err(|error| the_catalog_error(&error))?;
    let mut by_version = BTreeMap::new();
    for asset in assets {
        let Some((_, version)) = mirror::the_record_at(&asset.asset_path) else {
            continue;
        };
        let bytes = the_content(state, &asset.digest).await?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<MirrorRecord>(&text) else {
            continue;
        };
        by_version.insert(version, record);
    }
    Ok(by_version)
}

/// The servable records of one name, read by the identity.
///
/// It is the exact read the group composes with: the rows of the name,
/// reached through the canonical key of the package, without walking the
/// catalog.
pub(crate) async fn the_records_of_name(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &str,
) -> Result<Vec<MirrorRecord>, Failure> {
    let (reader, _) = the_catalog(state)?;
    let account = context.account().as_str();
    let assets = reader
        .assets_of_package(
            account,
            &repository.repo_key,
            mirror::THE_DOCUMENTS_PREFIX,
            name,
        )
        .await
        .map_err(|error| the_catalog_error(&error))?;
    let now = state.identity.now();
    let mut records = Vec::with_capacity(assets.len());
    for asset in assets {
        let Some((asset_name, version)) = mirror::the_document_at(&asset.asset_path) else {
            continue;
        };
        if asset_name != name || version != asset.coordinates.package_version {
            continue;
        }
        let parsed = mcp::ServerName::parse(name).map_err(|_| the_divergent_identity())?;
        let record_path = mirror::record_path(parsed.namespace(), parsed.name(), &version);
        let Some(record) = the_record(state, reader.as_ref(), account, &record_path).await? else {
            continue;
        };
        if record.name != name || record.version != version {
            continue;
        }
        if !record.is_servable(now) {
            continue;
        }
        if record.provenance.document_digest != asset.digest.value {
            return Err(the_divergent_identity());
        }
        records.push(record);
    }
    records.sort_by(|one, other| one.version.cmp(&other.version));
    Ok(records)
}

/// The refusal of a mirror whose document and record do not agree: the
/// answer would name one identity and serve the provenance of another.
fn the_divergent_identity() -> Failure {
    Failure::unavailable("the mirror of the account does not agree with its records")
}

/// The record at a path, if there is one.
pub(crate) async fn the_record(
    state: &AppState,
    reader: &dyn CatalogReader,
    account: &str,
    path: &str,
) -> Result<Option<MirrorRecord>, Failure> {
    Ok(the_record_with_digest(state, reader, account, path)
        .await?
        .map(|(record, _)| record))
}

/// The record at a path, with the digest its pointer carries: the digest
/// is what a conditional write of the record demands, and its absence
/// says there is no record yet, so the write demands the path to be
/// empty instead.
async fn the_record_with_digest(
    state: &AppState,
    reader: &dyn CatalogReader,
    account: &str,
    path: &str,
) -> Result<Option<(MirrorRecord, ContentDigest)>, Failure> {
    let asset = match reader
        .asset(account, mirror::MIRROR_REPOSITORY_KEY, path)
        .await
    {
        Ok(asset) => asset,
        Err(CatalogError::Missing { .. }) => return Ok(None),
        Err(error) => return Err(the_catalog_error(&error)),
    };
    let digest = asset.digest.clone();
    let bytes = the_content(state, &asset.digest).await?;
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_str::<MirrorRecord>(&text) else {
        return Ok(None);
    };
    Ok(Some((record, digest)))
}

/// The state of the synchronization, as it is stored, with the digest its
/// pointer carries: the digest is what a conditional commit of the state
/// demands, and `None` says the state is not there yet, so the commit
/// demands it to be absent instead.
async fn the_state(
    state: &AppState,
    reader: &dyn CatalogReader,
    account: &str,
    upstream_id: &str,
) -> Result<(MirrorState, Option<ContentDigest>), Failure> {
    let asset = match reader
        .asset(
            account,
            mirror::MIRROR_REPOSITORY_KEY,
            &mirror::state_path(),
        )
        .await
    {
        Ok(asset) => asset,
        Err(CatalogError::Missing { .. }) => return Ok((MirrorState::of(upstream_id), None)),
        Err(error) => return Err(the_catalog_error(&error)),
    };
    let digest = asset.digest.clone();
    let bytes = the_content(state, &asset.digest).await?;
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok((MirrorState::of(upstream_id), Some(digest)));
    };
    Ok((
        serde_json::from_str(&text).unwrap_or_else(|_| MirrorState::of(upstream_id)),
        Some(digest),
    ))
}

/// The content of a digest.
async fn the_content(state: &AppState, digest: &ContentDigest) -> Result<Vec<u8>, Failure> {
    let store = state
        .content_store
        .as_ref()
        .ok_or_else(|| Failure::unavailable("the content store is not configured"))?;
    store
        .get(digest)
        .await
        .map_err(|_| Failure::unavailable("the content of the mirror cannot be read"))
}

/// The document of the manufacturer, read from the content store.
async fn the_document(state: &AppState, digest: &str) -> Result<Value, Failure> {
    let digest = ContentDigest::sha256(digest);
    let bytes = the_content(state, &digest).await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::unavailable("the content of the mirror is not a document"))
}

/// The record of the mirror, written.
///
/// The record is **mutable**: its provenance moves with every run
/// (`retrieved_at`, the validity), and the revision changes it too. Mutable
/// content cannot live under immutable coordinates: the catalog keeps one
/// row of version per coordinates and the row of a published version does
/// not change. So the record travels under **its own companion
/// coordinates, addressed by its content** — the same shape the npm
/// packument uses (`{name}#packument` addressed by the digest): the name
/// carries the `#record` suffix of a companion row, the version is the
/// digest of the record itself, and the path of the record is the pointer
/// that moves.
async fn write_the_record(
    state: &AppState,
    repository: &RepositoryDescriptor,
    record: &MirrorRecord,
    precondition: Option<Precondition>,
) -> Result<(), CatalogError> {
    let parsed =
        mcp::ServerName::parse(&record.name).map_err(|error| CatalogError::InvalidRequest {
            detail: format!("the name is not valid: {error}"),
        })?;
    let path = mirror::record_path(parsed.namespace(), parsed.name(), &record.version);
    let bytes = serde_json::to_vec(record).unwrap_or_default();
    let digest = ContentDigest::of_bytes(&bytes);
    write_the_asset(
        state,
        repository,
        &path,
        PackageCoordinates {
            package_name: format!("{}#record", record.name),
            package_version: digest.value.clone(),
        },
        &bytes,
        true,
        precondition,
    )
    .await
}

/// The state of the synchronization, written.
///
/// The state is the most mutable thing the mirror keeps: the cursor and the
/// watermark move with every run, and `last_run_at` moves even when nothing
/// else did. It lives under its own companion coordinates addressed by its
/// content (`{upstream}#state` at the digest of the state), so a run that
/// writes the same state twice writes nothing new and a run that moves the
/// cursor never collides with the row of the run before it.
async fn write_the_state(
    state: &AppState,
    repository: &RepositoryDescriptor,
    mirror_state: &MirrorState,
    precondition: Option<Precondition>,
) -> Result<(), CatalogError> {
    let bytes = serde_json::to_vec(mirror_state).unwrap_or_default();
    let digest = ContentDigest::of_bytes(&bytes);
    write_the_asset(
        state,
        repository,
        &mirror::state_path(),
        PackageCoordinates {
            package_name: format!("{}#state", mirror_state.upstream_id),
            package_version: digest.value.clone(),
        },
        &bytes,
        true,
        precondition,
    )
    .await
}

/// An asset of the mirror, written.
///
/// The coordinates are the caller's: the document of the manufacturer goes
/// under the coordinates of the descriptor (it is immutable and its digest
/// does not change), and the two companions go under their own
/// content-addressed ones.
async fn write_the_asset(
    state: &AppState,
    repository: &RepositoryDescriptor,
    path: &str,
    coordinates: PackageCoordinates,
    bytes: &[u8],
    overwrite: bool,
    precondition: Option<Precondition>,
) -> Result<(), CatalogError> {
    let digest = ContentDigest::of_bytes(bytes);
    write_the_content(state, &repository.account, bytes, digest.clone()).await?;
    let publication = Publication {
        repository: repository.repo_key.clone(),
        asset_path: path.to_string(),
        coordinates,
        digest,
        size_bytes: bytes.len() as u64,
        tags: Vec::new(),
        actor: "mcp.mirror".to_string(),
        correlation_id: String::new(),
        overwrite,
        precondition,
        subject: None,
    };
    let (_, writer) = the_catalog(state).map_err(|_| CatalogError::Unavailable {
        detail: "the catalog cannot be read".to_string(),
    })?;
    writer
        .publish(&repository.account, publication)
        .await
        .map(|_| ())
}

/// The content of the mirror, written in the content store.
async fn write_the_content(
    state: &AppState,
    account: &str,
    bytes: &[u8],
    digest: ContentDigest,
) -> Result<(), CatalogError> {
    let body = Body::from(bytes.to_vec());
    crate::resolution::write_the_content(state, account, body, Some(digest), None)
        .await
        .map(|_| ())
        .map_err(|error| CatalogError::Unavailable {
            detail: format!("the content cannot be written: {error:?}"),
        })
}

// ---------------------------------------------------------------------------
// The requests
// ---------------------------------------------------------------------------

/// The credential of the request.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<VerifiedContext, Failure> {
    the_context(state, headers)
        .await
        .map_err(|failure| match failure {
            crate::handlers::Authentication::Unauthorized => Failure::unauthorized(),
            crate::handlers::Authentication::Unavailable => {
                Failure::unavailable("the authenticator cannot answer")
            }
        })
}

/// The `400` of a request that the extractor could not read.
fn the_malformed(what: &str, rejection: impl std::fmt::Display) -> Failure {
    Failure::bad_request(format!(
        "the {what} of the request is not valid: {rejection}"
    ))
}
