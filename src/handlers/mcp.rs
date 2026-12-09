//! The MCP descriptor registry: the read dialect of the contract v0.1 and
//! the administrative publication of the descriptors.
//!
//! The surface is **two** surfaces and they answer different questions.
//!
//! - The **read** surface (`/v0.1/...`) speaks the dialect of the MCP
//!   Registry contract v0.1: the paths, the filters, the cursor and the
//!   shape of the answers are the ones of the contract, so that a client
//!   written for the contract finds here what it expects. It is
//!   authenticated, because a private registry that lists the descriptors
//!   of every account to everybody is not a private registry.
//! - The **publication** is administrative: `PUT
//!   /api/v1/mcp/servers/{name}/versions/{version}` is behind the
//!   administrative gate, and Cedar decides it. There is no
//!   OAuth of GitHub here and no identity of the public registry: the
//!   namespace of an account belongs to that account, and the publication
//!   is an act of the administration of the deployment.
//!
//! # What a publication does
//!
//! 1. The name and the version of the path are the name and the version of
//!    the document. A document that says another thing is refused: a
//!    descriptor published under a name it does not have is a descriptor
//!    that cannot be found.
//! 2. The document is checked against the **closed profile** of this
//!    registry ([`hodei_catalog::mcp::profile`]): only the controlled
//!    values and the reference slots it declares are accepted, and
//!    everything else is refused **before** anything is written.
//! 3. The document is validated against the **fixed** schema of the
//!    contract ([`hodei_catalog::mcp::schema`]). A document that is not a
//!    `server.json` of the contract is refused, and the refusal says what
//!    is wrong and where.
//! 4. The namespace of the document is the namespace of the account. The
//!    namespace of one account is not publishable by another.
//! 5. The packages the document points at are **resolved**: the ones that
//!    point at this deployment have to be really there, with the version
//!    and the digest the document declares. The ones that point somewhere
//!    else are recorded as references and are not pretended to be
//!    verified.
//! 6. The document is **composed** by the registry from the accepted
//!    slots, and it is that composed document that is stored, with its
//!    digest, its version and without the possibility of being rewritten.
//!
//! Every refusal happens **before** the first write: a refused publication
//! leaves no repository, no row, no attribute and no byte behind it.
//!
//! # What it does not do
//!
//! It does not run a server, does not install a package, does not rewrite
//! a signature and does not keep a credential. A descriptor is a document.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::{
    Extension, Json,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    CatalogError, CatalogReader, CatalogWriter, DigestScope, PackageCoordinates, Publication,
    RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode, mcp, repository_hrn,
};
use hodei_evidence::domain::content::ContentDigest;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit, the_context};

/// The maximum size of a descriptor document.
///
/// A `server.json` is a document, not an archive: the contract bounds it
/// and so does this surface.
pub const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

/// The region of the repositories of the deployment.
const DEFAULT_REGION: &str = "eu";

/// The reader of the catalog of the deployment.
type CatalogReaderPort<'a> = &'a Arc<dyn CatalogReader>;

/// The writer of the catalog of the deployment.
type CatalogWriterPort<'a> = &'a Arc<dyn CatalogWriter>;

/// The key under which the registry of the contract manages its metadata.
///
/// It is the only `_meta` key the contract defines for a registry, and it
/// is where the state of a record goes: when it was published, when it
/// was touched and whether it is the latest version of its server.
const REGISTRY_META: &str = "io.modelcontextprotocol.registry/official";

/// The detail of the `404` of a server that does not exist.
///
/// It is the message of the upstream, and the upstream answers with it
/// both for a server that does not exist and for a version that does not
/// exist: a client of the contract reads the status, and the message is
/// the same one the contract says.
const SERVER_NOT_FOUND: &str = "Server not found";

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

/// A failure of the surface.
///
/// The shape of the answer is the one of the contract: a **problem** with
/// a title, a status and a detail, and the individual errors when the
/// failure is about the document.
#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    title: &'static str,
    detail: String,
    errors: Vec<mcp::schema::Issue>,
}

impl Failure {
    pub(crate) fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    pub(crate) fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            title: "Unauthorized",
            detail: "the request has no credential that the registry understands".to_string(),
            errors: Vec::new(),
        }
    }

    pub(crate) fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            title: "Forbidden",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    pub(crate) fn not_found(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            title: "Not Found",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    pub(crate) fn unprocessable(
        detail: impl Into<String>,
        errors: Vec<mcp::schema::Issue>,
    ) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            title: "Unprocessable Entity",
            detail: detail.into(),
            errors,
        }
    }

    pub(crate) fn conflict(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            title: "Conflict",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    pub(crate) fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            title: "Service Unavailable",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    /// The `502` of an upstream that could not be read.
    ///
    /// It is a different answer from the `503` of the service that is not
    /// available: here the service is fine and the **upstream** is not.
    pub(crate) fn bad_gateway(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            title: "Bad Gateway",
            detail: detail.into(),
            errors: Vec::new(),
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let body = json!({
            "type": "about:blank",
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": self.detail,
            "errors": self.errors,
        });
        let mut response = (self.status, Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/problem+json"),
        );
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

// ---------------------------------------------------------------------------
// The failure modes of the surface
// ---------------------------------------------------------------------------

/// The type of content of a failure of the handler.
///
/// The registry answers like the dialect of the contract answers: a
/// **problem** of RFC 9457, with its type, its title, its status and its
/// detail.
pub const PROBLEM: &str = "application/problem+json";

/// The type of content of a failure of the administrative gate.
///
/// The gate answers before any handler runs, and it answers in **plain
/// text**: a line that says what happened, and nothing else. It is not
/// the dialect of the contract, and pretending that it is would be a
/// lie in the contract.
pub const PLAIN: &str = "text/plain; charset=utf-8";

/// The status of the answer of the administrative gate when the
/// authorization cannot be asked.
///
/// The gate answers with it and the catalogue of the failure modes names
/// it: the two are the same constant, so the code that serves the answer
/// and the catalogue that describes it cannot stop agreeing.
pub const ADMIN_GATE_UNAVAILABLE: u16 = 500;

/// The type of content of the answer of the administrative gate when the
/// authorization cannot be asked.
///
/// The gate answers with it, for the same reason that
/// [`ADMIN_GATE_UNAVAILABLE`] is the same constant on both sides.
pub const ADMIN_GATE_UNAVAILABLE_FORM: &str = PLAIN;

/// A failure that the surface can serve.
///
/// The list is the **catalogue of the failure modes of the surface**, and
/// it lives here, next to the handlers that serve them, because a
/// catalogue of failures that lives in another file drifts from the code
/// it describes.
///
/// The check of the task (`tests/hsp372_mcp_registry.rs`) reads this list,
/// **provokes** every case it can and compares two things: the status and
/// the type of content that the code really serves, and what the OpenAPI
/// declares for that operation. A failure mode that the code can serve and
/// that the contract does not declare is the defect that this list exists
/// to catch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureMode {
    /// The key of the case: the identifier that the check of the task
    /// uses to provoke it.
    pub key: &'static str,
    /// The case: what happens, in the words of the code.
    pub case: &'static str,
    /// The operation of the contract that serves it: the `operationId` of
    /// the OpenAPI.
    pub operation: &'static str,
    /// The status the code serves.
    pub status: u16,
    /// The type of content the code serves.
    pub content_type: &'static str,
    /// Whether the check of the task can provoke this case.
    ///
    /// The `500` of the administrative gate is the case that cannot be
    /// provoked: it needs a resource that the legacy HRN refuses, and
    /// every account the authenticator admits is one that it accepts.
    /// The case is still in the list, and the contract still has to
    /// declare it: what cannot be provoked can still be served.
    ///
    /// A case that cannot be provoked publishes its answer as a constant
    /// of the code that serves it ([`ADMIN_GATE_UNAVAILABLE`] and
    /// [`ADMIN_GATE_UNAVAILABLE_FORM`]), and this list names that
    /// constant instead of a literal: the description of the answer and
    /// the answer itself are the same thing, and the check of the task
    /// ties them to the contract.
    pub exercisable: bool,
}

/// The failure modes of the surface.
///
/// **The limit of this list**: it is exhaustive for the failure modes of
/// the operations it names, that is, for what these handlers and the
/// administrative gate that wraps the publication can answer. A new
/// failure mode is added here, and the check of the task fails until it
/// is exercised and until the contract declares it.
///
/// The list is read in **both** directions by the check of the task: what
/// the list names has to be declared by the contract, and what the
/// contract declares has to be in the list. A contract that declares a
/// state that the code does not serve is a drift, and a code that serves
/// a form that the contract does not declare is a drift too.
///
/// The transport of the service is not part of it: the timeout of the
/// request and the preflight of CORS are layers of the service, not
/// answers of these operations.
pub const THE_FAILURE_MODES: &[FailureMode] = &[
    // -- mcpPublishServerVersion ---
    FailureMode {
        key: "publish_no_credential",
        case: "the publication arrives without a credential",
        operation: "mcpPublishServerVersion",
        status: 401,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "publish_permission_denied",
        case: "the publication arrives and the administrative gate denies it",
        operation: "mcpPublishServerVersion",
        status: 403,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "publish_authorization_unavailable",
        case: "the publication arrives and the administrative gate cannot ask for the permission",
        operation: "mcpPublishServerVersion",
        status: ADMIN_GATE_UNAVAILABLE,
        content_type: ADMIN_GATE_UNAVAILABLE_FORM,
        exercisable: false,
    },
    FailureMode {
        key: "publish_bad_name",
        case: "the name of the path is not a name of a server",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_bad_path",
        case: "the path of the publication cannot be read",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_bad_version",
        case: "the version of the path is a range and not a version",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_body_is_not_a_document",
        case: "the body of the publication is not a document",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_name_mismatch",
        case: "the name of the document is not the name of the path",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_version_mismatch",
        case: "the version of the document is not the version of the path",
        operation: "mcpPublishServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_foreign_namespace",
        case: "the namespace of the descriptor is not the namespace of the account",
        operation: "mcpPublishServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_package_permission_denied",
        case: "the publication points at a package of this deployment that the account cannot read",
        operation: "mcpPublishServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_outside_the_profile",
        case: "the document does not fit the closed profile of the registry",
        operation: "mcpPublishServerVersion",
        status: 422,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_conflict",
        case: "the version is already published with another document",
        operation: "mcpPublishServerVersion",
        status: 409,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_package_not_here",
        case: "a package of the document is not really there",
        operation: "mcpPublishServerVersion",
        status: 422,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_catalog_unavailable",
        case: "the catalog cannot be read",
        operation: "mcpPublishServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "publish_catalog_missing",
        case: "the catalog answers that the repository of the account is not there",
        operation: "mcpPublishServerVersion",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpPublishServerVersion ---
    // -- mcpDescribeServerVersion ---
    FailureMode {
        key: "describe_no_credential",
        case: "the resolution arrives without a credential",
        operation: "mcpDescribeServerVersion",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_permission_denied",
        case: "the resolution arrives and the permission to read the registry is denied",
        operation: "mcpDescribeServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_package_permission_denied",
        case: "the descriptor points at a package of this deployment that the account cannot read",
        operation: "mcpDescribeServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_bad_name",
        case: "the name of the path is not a name of a server",
        operation: "mcpDescribeServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_bad_path",
        case: "the path of the resolution cannot be read",
        operation: "mcpDescribeServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_not_found",
        case: "there is no descriptor with that name and that version",
        operation: "mcpDescribeServerVersion",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_package_not_here",
        case: "a package of the descriptor is not really there any more",
        operation: "mcpDescribeServerVersion",
        status: 422,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_catalog_unavailable",
        case: "the catalog cannot be read",
        operation: "mcpDescribeServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "describe_authenticator_unavailable",
        case: "the resolution arrives and the authenticator cannot answer",
        operation: "mcpDescribeServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpDescribeServerVersion ---
    // -- mcpListServers ---
    FailureMode {
        key: "list_no_credential",
        case: "the listing arrives without a credential",
        operation: "mcpListServers",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_permission_denied",
        case: "the listing arrives and the permission to read the registry is denied",
        operation: "mcpListServers",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_bad_filter",
        case: "a filter of the listing does not hold",
        operation: "mcpListServers",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_bad_query",
        case: "the query of the listing cannot be read",
        operation: "mcpListServers",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_short_search",
        case: "the search is too short",
        operation: "mcpListServers",
        status: 422,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_catalog_unavailable",
        case: "the catalog cannot be read",
        operation: "mcpListServers",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "list_authenticator_unavailable",
        case: "the listing arrives and the authenticator cannot answer",
        operation: "mcpListServers",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpListServers ---
    // -- mcpListServerVersions ---
    FailureMode {
        key: "versions_no_credential",
        case: "the versions arrive without a credential",
        operation: "mcpListServerVersions",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_permission_denied",
        case: "the versions arrive and the permission to read the registry is denied",
        operation: "mcpListServerVersions",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_bad_name",
        case: "the name of the path is not a name of a server",
        operation: "mcpListServerVersions",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_bad_path",
        case: "the path of the versions cannot be read",
        operation: "mcpListServerVersions",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_not_found",
        case: "there is no server with that name",
        operation: "mcpListServerVersions",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_catalog_unavailable",
        case: "the catalog cannot be read",
        operation: "mcpListServerVersions",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "versions_authenticator_unavailable",
        case: "the versions arrive and the authenticator cannot answer",
        operation: "mcpListServerVersions",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpListServerVersions ---
    // -- mcpGetServerVersion ---
    FailureMode {
        key: "version_no_credential",
        case: "the version arrives without a credential",
        operation: "mcpGetServerVersion",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_permission_denied",
        case: "the version arrives and the permission to read the registry is denied",
        operation: "mcpGetServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_bad_name",
        case: "the name of the path is not a name of a server",
        operation: "mcpGetServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_bad_path",
        case: "the path of the version cannot be read",
        operation: "mcpGetServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_not_found",
        case: "there is no server or no version with that name",
        operation: "mcpGetServerVersion",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_catalog_unavailable",
        case: "the catalog cannot be read",
        operation: "mcpGetServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "version_authenticator_unavailable",
        case: "the version arrives and the authenticator cannot answer",
        operation: "mcpGetServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpGetServerVersion ---
    // -- mcpValidateServer ---
    FailureMode {
        key: "validate_no_credential",
        case: "the validation arrives without a credential",
        operation: "mcpValidateServer",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "validate_body_is_not_a_document",
        case: "the body of the validation is not a document",
        operation: "mcpValidateServer",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "validate_authenticator_unavailable",
        case: "the validation arrives and the authenticator cannot answer",
        operation: "mcpValidateServer",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpValidateServer ---
    // The mirror of the upstream MCP registry (HSP-380). It is the same
    // surface: the catalogue of the failure modes of the MCP surface
    // grows with the operations it serves, and the check of the task
    // reads it in both directions.
    FailureMode {
        key: "mirror_sync_no_credential",
        case: "the synchronization arrives without a credential",
        operation: "mcpMirrorSync",
        status: 401,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_sync_permission_denied",
        case: "the synchronization arrives and the administrative gate denies it",
        operation: "mcpMirrorSync",
        status: 403,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_sync_authorization_unavailable",
        case: "the synchronization arrives and the administrative gate cannot ask for the permission",
        operation: "mcpMirrorSync",
        status: ADMIN_GATE_UNAVAILABLE,
        content_type: ADMIN_GATE_UNAVAILABLE_FORM,
        exercisable: false,
    },
    FailureMode {
        key: "mirror_sync_bad_request",
        case: "the body of the synchronization is not a document, or a limit does not hold",
        operation: "mcpMirrorSync",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_sync_unavailable",
        case: "the mirror is not configured, or the catalog is not available",
        operation: "mcpMirrorSync",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_sync_upstream_failed",
        case: "the upstream could not be read, or the egress policy does not allow it",
        operation: "mcpMirrorSync",
        status: 502,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpMirrorSync ---
    // -- mcpMirrorReview ---
    FailureMode {
        key: "mirror_review_no_credential",
        case: "the revision arrives without a credential",
        operation: "mcpMirrorReview",
        status: 401,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_review_permission_denied",
        case: "the revision arrives and the administrative gate denies it",
        operation: "mcpMirrorReview",
        status: 403,
        content_type: PLAIN,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_review_authorization_unavailable",
        case: "the revision arrives and the administrative gate cannot ask for the permission",
        operation: "mcpMirrorReview",
        status: ADMIN_GATE_UNAVAILABLE,
        content_type: ADMIN_GATE_UNAVAILABLE_FORM,
        exercisable: false,
    },
    FailureMode {
        key: "mirror_review_bad_request",
        case: "the name, the version or the decision of the revision do not hold",
        operation: "mcpMirrorReview",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_review_not_found",
        case: "there is no mirrored descriptor with that name and that version",
        operation: "mcpMirrorReview",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_review_unavailable",
        case: "the catalog is not available",
        operation: "mcpMirrorReview",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpMirrorReview ---
    // -- mcpMirrorListServers ---
    FailureMode {
        key: "mirror_list_no_credential",
        case: "the listing arrives without a credential",
        operation: "mcpMirrorListServers",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_list_permission_denied",
        case: "the listing arrives and the permission to read the mirror is denied",
        operation: "mcpMirrorListServers",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_list_bad_query",
        case: "a filter of the listing does not hold, or the query cannot be read",
        operation: "mcpMirrorListServers",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_list_unavailable",
        case: "the catalog or the authenticator is not available",
        operation: "mcpMirrorListServers",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpMirrorListServers ---
    // -- mcpMirrorGetServerVersion ---
    FailureMode {
        key: "mirror_version_no_credential",
        case: "the descriptor arrives without a credential",
        operation: "mcpMirrorGetServerVersion",
        status: 401,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_version_permission_denied",
        case: "the descriptor arrives and the permission to read the mirror is denied",
        operation: "mcpMirrorGetServerVersion",
        status: 403,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_version_bad_name",
        case: "the name of the path is not a name of a server",
        operation: "mcpMirrorGetServerVersion",
        status: 400,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_version_not_found",
        case: "there is no mirrored descriptor with that name and that version that may be served",
        operation: "mcpMirrorGetServerVersion",
        status: 404,
        content_type: PROBLEM,
        exercisable: true,
    },
    FailureMode {
        key: "mirror_version_unavailable",
        case: "the catalog or the authenticator is not available",
        operation: "mcpMirrorGetServerVersion",
        status: 503,
        content_type: PROBLEM,
        exercisable: true,
    },
    // -- mcpMirrorGetServerVersion ---
];

// ---------------------------------------------------------------------------
// The records
// ---------------------------------------------------------------------------

/// The factor of the walk's budget: the rows of the catalog one listing
/// request may examine, as a multiple of the page it serves. A filter that
/// discards almost everything cannot make one request walk the whole
/// catalog: the walk stops at the budget and names the cursor that follows
/// the last row it examined, so the next request starts exactly behind it
/// and the walk across requests neither repeats nor skips a row. The bound
/// is **per request**: the catalog is amortized over several requests, and
/// no single request pays for the world.
pub(crate) const THE_WALK_FACTOR: usize = 50;

/// The budget of the walk of one request, in rows examined.
pub(crate) fn the_walk_budget(limit: usize) -> usize {
    THE_WALK_FACTOR * limit.max(1)
}

/// A published descriptor, as the registry knows it.
#[derive(Debug, Clone)]
struct Record {
    name: String,
    version: String,
    digest: ContentDigest,
    size_bytes: u64,
    published_at: chrono::DateTime<chrono::Utc>,
}

impl Record {
    fn of(asset: &hodei_catalog::AssetRecord) -> Self {
        Self {
            name: asset.coordinates.package_name.clone(),
            version: asset.coordinates.package_version.clone(),
            digest: asset.digest.clone(),
            size_bytes: asset.size_bytes,
            published_at: asset.updated_at,
        }
    }
}

/// The parameters of a listing, as they arrive.
#[derive(Debug, Default, Deserialize)]
pub struct ListingParameters {
    cursor: Option<String>,
    limit: Option<String>,
    search: Option<String>,
    version: Option<String>,
    updated_since: Option<String>,
    include_deleted: Option<String>,
    /// The catalog the listing reads, when it is not the private
    /// registry: the key of a **group** of the catalogs of the account
    /// (HSP-383). The group is a view of the same dialect, not another
    /// discovery service.
    catalog: Option<String>,
}

/// The catalog a reading addresses, when it is not the private registry.
///
/// The Hodei view of one descriptor reads the registry by default; the
/// `catalog` parameter names a group of the catalogs of the account
/// instead.
#[derive(Debug, Default, Deserialize)]
pub struct CatalogSelection {
    catalog: Option<String>,
}

impl ListingParameters {
    fn the_query(&self) -> Result<mcp::ListQuery, Failure> {
        mcp::ListQuery::from_parameters(
            self.cursor.as_deref(),
            self.limit.as_deref(),
            self.search.as_deref(),
            self.version.as_deref(),
            self.updated_since.as_deref(),
            self.include_deleted.as_deref(),
        )
        .map_err(|error| match error {
            mcp::QueryError::ShortSearch => Failure::unprocessable(error.to_string(), Vec::new()),
            mcp::QueryError::Invalid(detail) => Failure::bad_request(detail),
        })
    }
}

// ---------------------------------------------------------------------------
// The registry of the account
// ---------------------------------------------------------------------------

/// The registry of the account: the repository that holds its descriptors.
///
/// A repository that does not exist is not an error of the read: the
/// account has published nothing yet, and the answer is an empty listing.
async fn the_registry(
    state: &AppState,
    context: &VerifiedContext,
) -> Result<Option<RepositoryDescriptor>, Failure> {
    let (reader, _) = the_catalog(state)?;
    match reader
        .repository(context.account().as_str(), mcp::REGISTRY_REPOSITORY_KEY)
        .await
    {
        // A repository of another format under the same key is not a
        // registry: it is a repository that happens to have the name.
        Ok(repository) if repository.format == RepositoryFormat::Raw => Ok(Some(repository)),
        Ok(_) => Ok(None),
        Err(CatalogError::Missing { .. }) | Err(CatalogError::Denied { .. }) => Ok(None),
        Err(_) => Err(Failure::unavailable("the catalog cannot be read")),
    }
}

fn the_catalog(
    state: &AppState,
) -> Result<(CatalogReaderPort<'_>, CatalogWriterPort<'_>), Failure> {
    match (&state.catalog_reader, &state.catalog_writer) {
        (Some(reader), Some(writer)) => Ok((reader, writer)),
        _ => Err(Failure::unavailable(
            "the catalog is not configured in this deployment",
        )),
    }
}

// ---------------------------------------------------------------------------
// The group of the catalogs (HSP-383)
// ---------------------------------------------------------------------------

/// The catalog a reading serves: the private registry of the account, or
/// a **group** of the catalogs of the account.
///
/// The group is not another discovery service: it is the same surface,
/// read through a composite catalog. The group is a repository of the
/// account (a raw one in the `group` modality) whose members are the
/// catalogs, in the order of the precedence: the first one that holds a
/// descriptor serves it. Who can read the group, and which members are
/// omitted because nobody can read them, is what the group walk of the
/// catalog decides, with [`hodei_catalog::group::Lookup::Hidden`].
enum TheCatalogView {
    /// The private registry of the account.
    Registry(Box<RepositoryDescriptor>),
    /// A group of the catalogs, with its readable leaves in the order of
    /// the precedence.
    Group(TheGroup),
}

/// A group of the catalogs of the account, resolved for one reading.
struct TheGroup {
    /// The key of the group: the repository it is stored as. The
    /// continuation of a walk of the group names it, so the cursor of one
    /// group is never read as the cursor of another.
    key: String,
    /// The leaf members the actor can read, in the order of the
    /// precedence. A member that is not here was omitted by the walk,
    /// and its names never reach the listing.
    members: Vec<RepositoryDescriptor>,
}

/// The catalog that a reading addresses.
///
/// Without a `catalog` parameter this is the private registry, and the
/// reading is exactly the one it has always been. With one, the key has
/// to name a raw repository in the `group` modality of the account: a
/// key that names nothing, or that names a repository that is not a
/// group of catalogs, is a catalog that holds nothing — the reading says
/// so the same way it says it of an account that published nothing, and
/// never says whether the key exists.
async fn the_catalog_view(
    state: &AppState,
    context: &VerifiedContext,
    catalog: Option<&str>,
) -> Result<Option<TheCatalogView>, Failure> {
    let Some(key) = catalog else {
        return the_registry(state, context).await.map(|registry| {
            registry.map(|descriptor| TheCatalogView::Registry(Box::new(descriptor)))
        });
    };
    let (reader, _) = the_catalog(state)?;
    let descriptor = match reader.repository(context.account().as_str(), key).await {
        Ok(descriptor) => descriptor,
        Err(CatalogError::Missing { .. }) | Err(CatalogError::Denied { .. }) => return Ok(None),
        Err(_) => return Err(Failure::unavailable("the catalog cannot be read")),
    };
    // A group of the MCP catalogs is a raw repository in the group
    // modality. Anything else under the same key is a repository that
    // happens to have the name.
    if descriptor.format != RepositoryFormat::Raw || descriptor.mode != RepositoryMode::Group {
        return Ok(None);
    }
    // The group is read with the same permission its own path applies:
    // Cedar decides on the group, and the group grants nothing the
    // direct path would refuse.
    the_decision(state, context, &descriptor)?;
    let members = crate::handlers::raw_group::the_leaves(state, context, &descriptor)
        .await
        .map_err(|_| {
            // The members were validated when the group was saved; a
            // group that no longer adds up is not resolved halfway.
            Failure::unavailable("the group of the catalogs does not resolve")
        })?;
    Ok(Some(TheCatalogView::Group(TheGroup {
        key: key.to_string(),
        members,
    })))
}

/// A descriptor of the group, with its origin kept.
///
/// The origin is the identity of the record: a descriptor of the private
/// registry and one of the mirror with the same name and version are two
/// records, and the group says which one it served. The mirror record is
/// kept whole: the answer keeps its revision and its references, and
/// loses nothing the catalog of origin knew.
struct GroupRecord {
    name: String,
    version: String,
    digest: ContentDigest,
    published_at: chrono::DateTime<chrono::Utc>,
    origin: mcp::group::CatalogOrigin,
    /// The record of the mirror, when the descriptor came from the
    /// mirror. `None` is a descriptor of the private registry.
    mirror: Option<mcp::mirror::MirrorRecord>,
    /// The size of the stored document, when the catalog of origin
    /// records it. The mirror keeps the size in the row of its document,
    /// and the group reads it there when the view of one descriptor
    /// needs it.
    size_bytes: Option<u64>,
}

/// The composed records of one name, read by the identity of the name.
///
/// Every member is asked for **its** rows of the name - through the
/// canonical key of the package, never through a walk of the catalog - and
/// the composition decides which of them the group serves, with the
/// collisions it names. It is the read the versions of one server are
/// served with in the group view, and the read the rule of the latest
/// version is asked with: a page of the group never needs the latest of
/// the whole catalog to say which of its rows is the latest one.
async fn the_group_records_of_name(
    state: &AppState,
    context: &VerifiedContext,
    group: &TheGroup,
    name: &str,
) -> Result<(Vec<GroupRecord>, Vec<mcp::group::Collision>), Failure> {
    the_catalog(state)?;
    let mut members: Vec<Vec<mcp::group::CatalogEntry>> = Vec::with_capacity(group.members.len());
    // The records each member holds of the name: the composition decides
    // which of them the group serves, and the served one is found **by the
    // member the entry names**, never by the coordinates alone. A lookup by
    // coordinates alone would let a map of another member answer for the
    // entry that won, and the answer would name one origin while serving
    // another's document: exactly the confused identity the group exists
    // not to have.
    let mut private: BTreeMap<(String, String, String), Record> = BTreeMap::new();
    let mut mirrored: BTreeMap<(String, String, String), mcp::mirror::MirrorRecord> =
        BTreeMap::new();
    for leaf in &group.members {
        let mut entries = Vec::new();
        if leaf.repo_key == mcp::mirror::MIRROR_REPOSITORY_KEY {
            for record in
                crate::handlers::mcp_mirror::the_records_of_name(state, context, leaf, name).await?
            {
                entries.push(mcp::group::CatalogEntry {
                    origin: mcp::group::CatalogOrigin::the_mirror(&record.provenance.upstream_id),
                    member: leaf.repo_key.clone(),
                    name: record.name.clone(),
                    version: record.version.clone(),
                    // The digest the composition compares with is the
                    // **value** of the digest: both catalogs hold their
                    // documents in the same content store, and the value
                    // is the identity of the bytes.
                    digest: record.provenance.document_digest.clone(),
                    published_at: record
                        .provenance
                        .published_at
                        .unwrap_or(record.provenance.retrieved_at),
                });
                mirrored.insert(
                    (
                        leaf.repo_key.clone(),
                        record.name.clone(),
                        record.version.clone(),
                    ),
                    record,
                );
            }
        } else {
            for record in the_records_of_name(state, context, leaf, name).await? {
                entries.push(mcp::group::CatalogEntry {
                    origin: mcp::group::CatalogOrigin::the_private(),
                    member: leaf.repo_key.clone(),
                    name: record.name.clone(),
                    version: record.version.clone(),
                    digest: record.digest.value.clone(),
                    published_at: record.published_at,
                });
                private.insert(
                    (
                        leaf.repo_key.clone(),
                        record.name.clone(),
                        record.version.clone(),
                    ),
                    record,
                );
            }
        }
        members.push(entries);
    }

    let composition = mcp::group::the_composition(&members);
    let records = composition
        .entries
        .into_iter()
        .map(|entry| -> Result<GroupRecord, Failure> {
            // The record that is served is the one the entry names: the
            // member it came from, at the coordinates it was composed
            // from. And the identity is **affirmed**, never assumed: the
            // digest the entry carried is the digest of the record that
            // is served, and a map that says another thing does not get
            // served half-argued - the reading answers with the same
            // refusal a catalog that cannot be read answers with.
            let coordinates = (
                entry.member.clone(),
                entry.name.clone(),
                entry.version.clone(),
            );
            let (digest, published_at, size_bytes, mirror) = match entry.origin {
                mcp::group::CatalogOrigin::Private => {
                    let record = private
                        .remove(&coordinates)
                        .ok_or_else(the_divergent_composition)?;
                    if record.digest.value != entry.digest {
                        return Err(the_divergent_composition());
                    }
                    (
                        record.digest.clone(),
                        record.published_at,
                        Some(record.size_bytes),
                        None,
                    )
                }
                mcp::group::CatalogOrigin::Mirrored { .. } => {
                    let record = mirrored
                        .remove(&coordinates)
                        .ok_or_else(the_divergent_composition)?;
                    if record.provenance.document_digest != entry.digest {
                        return Err(the_divergent_composition());
                    }
                    (
                        ContentDigest::sha256(record.provenance.document_digest.clone()),
                        record
                            .provenance
                            .published_at
                            .unwrap_or(record.provenance.retrieved_at),
                        None,
                        Some(record),
                    )
                }
            };
            Ok(GroupRecord {
                name: entry.name,
                version: entry.version,
                digest,
                published_at,
                origin: entry.origin,
                mirror,
                size_bytes,
            })
        })
        .collect::<Result<Vec<GroupRecord>, Failure>>()?;
    Ok((records, composition.collisions))
}

/// One window of the walk of a member of the group: the records the
/// member holds that follow an identity, composed for the group.
struct TheMemberWindow {
    /// The records of the member, in the order of the identity.
    records: Vec<GroupRecord>,
    /// The identity to continue behind: the last row the catalog handed,
    /// served or not.
    after: Option<(String, String)>,
    /// Whether the member may hold more rows behind this window.
    more: bool,
    /// The rows of the catalog this window examined, whatever it handed:
    /// the number the budget of the request is spent with.
    examined: usize,
}

/// The window of the private registry as a member of the group: the
/// descriptors that follow an identity, with the origin and the digest
/// the composition reads.
///
/// The allowance is the number of rows this member may examine in the
/// request it is part of: the window never reads past it, so a member
/// flooded with rows pays its own share of the budget and not the share of
/// the others.
async fn the_private_member_window(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    after: Option<(String, String)>,
    take: usize,
    allowance: usize,
) -> Result<TheMemberWindow, Failure> {
    let window = the_private_window(state, context, repository, after, take, allowance).await?;
    Ok(TheMemberWindow {
        after: window.after,
        more: window.more,
        examined: window.examined,
        records: window
            .records
            .into_iter()
            .map(|record| GroupRecord {
                name: record.name,
                version: record.version,
                digest: record.digest,
                published_at: record.published_at,
                origin: mcp::group::CatalogOrigin::the_private(),
                mirror: None,
                size_bytes: Some(record.size_bytes),
            })
            .collect(),
    })
}

/// The window of the mirror as a member of the group: the servable
/// records that follow an identity. The digest the composition compares
/// with is the **value** of the digest: both catalogs hold their documents
/// in the same content store, and the value is the identity of the bytes.
///
/// The allowance is the number of rows this member may examine in the
/// request it is part of: the window never reads past it, so a mirror
/// saturated with rows that yield no record pays its own share of the
/// budget and not the share of the others.
async fn the_mirror_member_window(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    after: Option<(String, String)>,
    take: usize,
    allowance: usize,
) -> Result<TheMemberWindow, Failure> {
    let window =
        crate::handlers::mcp_mirror::the_window(state, context, repository, after, take, allowance)
            .await?;
    Ok(TheMemberWindow {
        after: window.after,
        more: window.more,
        examined: window.examined,
        records: window
            .records
            .into_iter()
            .map(|record| GroupRecord {
                name: record.name.clone(),
                version: record.version.clone(),
                digest: ContentDigest::sha256(record.provenance.document_digest.clone()),
                published_at: record
                    .provenance
                    .published_at
                    .unwrap_or(record.provenance.retrieved_at),
                origin: mcp::group::CatalogOrigin::the_mirror(&record.provenance.upstream_id),
                mirror: Some(record),
                size_bytes: None,
            })
            .collect(),
    })
}

/// The window of the member the leaf names: the mirror contributes the
/// records that are servable, the other members the descriptors their
/// catalogs hold at the path of a descriptor and with the coordinates of
/// it.
async fn the_member_window(
    state: &AppState,
    context: &VerifiedContext,
    leaf: &RepositoryDescriptor,
    after: Option<(String, String)>,
    take: usize,
    allowance: usize,
) -> Result<TheMemberWindow, Failure> {
    if leaf.repo_key == mcp::mirror::MIRROR_REPOSITORY_KEY {
        the_mirror_member_window(state, context, leaf, after, take, allowance).await
    } else {
        the_private_member_window(state, context, leaf, after, take, allowance).await
    }
}

/// The state of a member of the group during a walk.
struct TheMember {
    /// The member, as the group names it.
    leaf: RepositoryDescriptor,
    /// The window it holds: the records it has not handed yet.
    window: TheMemberWindow,
    /// Whether the member has no more rows to give.
    exhausted: bool,
    /// Whether the member was examined in this request. A member that
    /// was not is a frontier **unknown**: nothing is known of the rows
    /// it holds, and an unknown frontier is not a frontier exhausted.
    pulled: bool,
    /// The rows the member may still examine in this request: its own
    /// share of the budget of the request.
    allowance: usize,
}

/// The page of the group the query asks for: the composition of the
/// members, walked by identity.
///
/// The walk asks every member for the records that follow the cursor,
/// **one window of the catalog at a time**, and composes the
/// identity-smallest coordinate the members hold: the first member that
/// holds the coordinates serves them, and a member that holds the same
/// coordinates with another content is a collision, named. The
/// composition of a coordinate depends on the coordinate alone, so a walk
/// that crosses pages neither repeats nor skips one, whatever the
/// collisions are: the cursor the answer names is the identity of the
/// last coordinate served, and the page that follows it composes the
/// coordinates that follow it from the same windows of the same members.
///
/// The budget of the request is **split among the members**: every member
/// has its own share of the rows it may examine, so a member flooded with
/// rows that yield no record pays its own share and not the share of the
/// others. And the frontier of a member is the last row it **examined**,
/// never the last row it served: a member that examined its rows up to a
/// frontier holds no record behind it, and a member that was not examined
/// holds an **unknown** frontier, which is not a frontier exhausted.
async fn the_group_page(
    state: &AppState,
    context: &VerifiedContext,
    group: &TheGroup,
    query: &mcp::ListQuery,
) -> Result<
    (
        Vec<GroupRecord>,
        Vec<mcp::group::Collision>,
        Option<mcp::Cursor>,
        BTreeMap<String, String>,
    ),
    Failure,
> {
    the_catalog(state)?;
    // The cursor of a group names the group it belongs to: the
    // continuation of a walk of another group is not the continuation of
    // this one, and the walk never starts in the middle of a group it
    // does not know.
    if let Some(cursor) = &query.cursor
        && cursor.scope.as_deref() != Some(group.key.as_str())
    {
        return Err(Failure::bad_request(
            "the cursor is not a cursor of this group",
        ));
    }
    let mut latest = TheLatest::default();
    // The budget of the request, in rows of the catalog the walk examines:
    // the pulls of the member windows pay it (each pull discounts the rows
    // it examined), the composition walks on what the pulls handed, and
    // both stop **on the boundary of an identity** — never in the middle
    // of one — so the collisions of every composed coordinate are recorded
    // before the cut. A member flooded with rows that yield no records
    // cannot make one request read its whole catalog, pull by pull: a pull
    // that finds the budget spent is the last one.
    let budget = the_walk_budget(query.limit);
    // The share of the budget of every member: the budget is **split**
    // among the members and not spent by the first one that finds rows to
    // examine. A member that is flooded with rows that yield no record
    // cannot exhaust the budget of the others: each member pays its own
    // share, and the members that hold records are still read.
    let share = (budget / group.members.len().max(1)).max(1);
    let mut members: Vec<TheMember> = group
        .members
        .iter()
        .map(|leaf| TheMember {
            leaf: leaf.clone(),
            window: TheMemberWindow {
                records: Vec::new(),
                after: query
                    .cursor
                    .as_ref()
                    .map(|cursor| (cursor.name.clone(), cursor.version.clone())),
                more: true,
                examined: 0,
            },
            exhausted: false,
            pulled: false,
            allowance: share,
        })
        .collect();
    let mut page: Vec<GroupRecord> = Vec::with_capacity(query.limit);
    let mut collisions: Vec<mcp::group::Collision> = Vec::new();
    // The members every collision already named as kept out. The dedup is
    // **by member**, never by origin: two members that hold the same
    // coordinates with different content are two records, even when their
    // origin says the same thing. A dedup by origin would silence the
    // second one, and a collision that nobody can see is a choice made in
    // silence.
    let mut named: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut next: Option<mcp::Cursor> = None;
    'walk: loop {
        // The members whose window ran out ask for the window that
        // follows, while they may hold more — and while their own share of
        // the budget of the request has allowance for the pull. A member
        // left with an empty window and its catalog behind is **blocked**:
        // it examined its rows up to its frontier and handed none.
        for member in &mut members {
            while member.window.records.is_empty() && !member.exhausted {
                if member.allowance == 0 {
                    break;
                }
                let window = the_member_window(
                    state,
                    context,
                    &member.leaf,
                    member.window.after.clone(),
                    query.limit,
                    member.allowance,
                )
                .await?;
                member.allowance = member.allowance.saturating_sub(window.examined);
                member.exhausted = !window.more;
                member.pulled = true;
                // A window that examined no row and holds no record is a
                // member that cannot advance: the pull is not repeated,
                // or the walk would spin on a catalog that gives nothing.
                let stalled = window.examined == 0 && window.records.is_empty();
                member.window = window;
                if stalled {
                    break;
                }
            }
        }
        // The members blocked without records bound the composition: they
        // examined every row up to their frontier and handed none, so any
        // identity up to that frontier is complete without them — and an
        // identity beyond it may need the rows they hold behind. A member
        // that was never examined is not among them: its frontier is
        // **unknown**, and an unknown frontier binds the walk more than an
        // exhausted one.
        let blocked_frontier = members
            .iter()
            .filter(|member| member.pulled && member.window.records.is_empty() && !member.exhausted)
            .filter_map(|member| member.window.after.clone())
            .min();
        let unknown = members.iter().any(|member| !member.pulled);
        if unknown {
            // A member that was not examined: nothing is known of the
            // rows it holds, so the walk composes no identity and names
            // no continuation. The frontier of an unknown member is not a
            // frontier exhausted, and the cursor is never advanced behind
            // the results it may hold.
            next = None;
            break 'walk;
        }
        // The identity-smallest coordinate the members hold.
        let identity = members
            .iter()
            .filter_map(|member| member.window.records.first())
            .map(|record| (record.name.clone(), record.version.clone()))
            .min();
        let Some(identity) = identity else {
            // Nothing is held anywhere: every member is exhausted, or
            // blocked by its share of the budget, or was never pulled. The
            // walk stops where the members stand. A blocked member leaves
            // its frontier as the stop — the rows up to there are
            // resolved — and the frontier names the continuation when it
            // advances the cursor of this request. When it does not, the
            // walk ends without continuation: bounded, and declared.
            next = the_continuation(group, &blocked_frontier, query.cursor.as_ref());
            break 'walk;
        };
        if blocked_frontier
            .as_ref()
            .is_some_and(|frontier| identity > *frontier)
        {
            // The identity cannot be composed without the blocked member:
            // it may hold rows behind its frontier. The walk stops at the
            // frontier the blocked members stand at — **not** at the last
            // identity it composed: a cursor that names the last identity
            // would make the next request walk the very same rows again,
            // and the walk would never end.
            next = the_continuation(group, &blocked_frontier, query.cursor.as_ref());
            break 'walk;
        }
        // Every member that holds the coordinate hands its record: the
        // first serves, the others are named when their content is
        // another's.
        let mut served: Option<GroupRecord> = None;
        for member in &mut members {
            while let Some(front) = member.window.records.first() {
                if front.name != identity.0 || front.version != identity.1 {
                    break;
                }
                let record = member.window.records.remove(0);
                match &served {
                    None => served = Some(record),
                    Some(first) => {
                        if first.digest.value != record.digest.value {
                            let recorded = named.entry(identity.clone()).or_default();
                            if !recorded.contains(&member.leaf.repo_key) {
                                recorded.push(member.leaf.repo_key.clone());
                                match collisions.iter_mut().find(|collision| {
                                    collision.name == identity.0 && collision.version == identity.1
                                }) {
                                    Some(collision) => {
                                        collision.kept_out.push(record.origin.clone())
                                    }
                                    None => collisions.push(mcp::group::Collision {
                                        name: identity.0.clone(),
                                        version: identity.1.clone(),
                                        served: first.origin.clone(),
                                        kept_out: vec![record.origin.clone()],
                                    }),
                                }
                            }
                        }
                    }
                }
            }
        }
        let record = served.expect("the identity came from the front of a member");
        if the_group_record_matches(state, context, group, &record, query, &mut latest).await? {
            page.push(record);
        }
        if page.len() == query.limit {
            let rows_behind = members
                .iter()
                .any(|member| !member.window.records.is_empty() || !member.exhausted);
            if rows_behind {
                next = page
                    .last()
                    .map(|record| mcp::Cursor::of_scope(&group.key, &record.name, &record.version));
            }
            break 'walk;
        }
        // The allowance gates the **pulls**, not the composition: what the
        // pulls handed is paid work, and the walk composes it whole. When
        // the windows run dry, the loop goes back to the refills — which
        // find the share of the member spent and leave it blocked, so the
        // walk stops at the frontier the members stand at.
    }
    // The mark of the latest is a statement about **the names the page
    // serves**, whatever the filter asked: the latest of every returned
    // name is read by the identity, once per name, so the ordinary listing
    // and the exact version filter answer the same mark the `latest`
    // filter does.
    for name in page
        .iter()
        .map(|record| record.name.clone())
        .collect::<BTreeSet<_>>()
    {
        latest.of_group(state, context, group, &name).await?;
    }
    Ok((page, collisions, next, latest.the_map()))
}

/// The continuation of the walk of a group: the identity the next request
/// starts behind.
///
/// The frontier of the members that hold nothing and may hold more is the
/// identity up to which their rows are resolved: the walk stops there,
/// and the next request starts strictly behind it. A frontier that does
/// not advance the cursor of the request names no continuation: the walk
/// is over, and it says so.
fn the_continuation(
    group: &TheGroup,
    frontier: &Option<(String, String)>,
    cursor: Option<&mcp::Cursor>,
) -> Option<mcp::Cursor> {
    let (name, version) = frontier.as_ref()?;
    if cursor.is_some_and(|cursor| (name, version) <= (&cursor.name, &cursor.version)) {
        return None;
    }
    Some(mcp::Cursor::of_scope(&group.key, name, version))
}

/// Whether a record of the group answers what the query asks.
///
/// The filters of the query are decided per record, while the walk runs;
/// the rule of the latest version is asked **by the identity** of the
/// name, never over the whole catalog.
async fn the_group_record_matches(
    state: &AppState,
    context: &VerifiedContext,
    group: &TheGroup,
    record: &GroupRecord,
    query: &mcp::ListQuery,
    latest: &mut TheLatest,
) -> Result<bool, Failure> {
    if let Some(search) = &query.search
        && !record.name.to_lowercase().contains(&search.to_lowercase())
    {
        return Ok(false);
    }
    if let Some(version) = &query.version {
        if version == "latest" {
            let latest_version = latest.of_group(state, context, group, &record.name).await?;
            if latest_version.as_deref() != Some(record.version.as_str()) {
                return Ok(false);
            }
        } else if record.version != *version {
            return Ok(false);
        }
    }
    if let Some(since) = query.updated_since
        && record.published_at < since
    {
        return Ok(false);
    }
    Ok(true)
}

/// The refusal of a composition whose records do not agree with the
/// entries it served: the answer would name one origin and serve
/// another's document, and the group does not confuse identities. It is
/// the same refusal a catalog that cannot be read answers with, which
/// the contract of every read of this surface already declares.
fn the_divergent_composition() -> Failure {
    Failure::unavailable("the composition of the group does not agree with its records")
}

/// One item of the group listing: the document, the `_meta` of the
/// contract, and the identity the group adds — where it came from, and
/// whether its coordinates carry a collision.
fn the_group_item(
    record: &GroupRecord,
    document: &Value,
    latest: &BTreeMap<String, String>,
    collisions: &[mcp::group::Collision],
) -> Value {
    let is_latest = latest.get(&record.name).map(String::as_str) == Some(record.version.as_str());
    let (status, published_at, updated_at) = match &record.mirror {
        None => (
            "active",
            record.published_at.to_rfc3339(),
            record.published_at.to_rfc3339(),
        ),
        Some(mirror) => (
            mirror.provenance.status.as_str(),
            mirror
                .provenance
                .published_at
                .unwrap_or(mirror.provenance.retrieved_at)
                .to_rfc3339(),
            mirror.provenance.retrieved_at.to_rfc3339(),
        ),
    };
    let mut item = json!({
        "server": document,
        "_meta": {
            REGISTRY_META: {
                "status": status,
                "statusChangedAt": updated_at,
                "publishedAt": published_at,
                "updatedAt": updated_at,
                "isLatest": is_latest,
            }
        },
        "origin": record.origin,
    });
    if let Some(collision) = collisions
        .iter()
        .find(|collision| collision.name == record.name && collision.version == record.version)
    {
        item["collision"] =
            serde_json::to_value(collision).expect("the collision is written as it is declared");
    }
    item
}

/// The view of one descriptor of the group: the document, its identity,
/// and what this deployment can do with the packages it points at.
///
/// The revision and the references of a mirrored descriptor are kept:
/// the answer carries the approval of the record and the state of its
/// packages, and the resolution says where the packages really are. The
/// group publishes nothing here: this is a reading, and the only writers
/// of the catalogs are the publication and the synchronization.
async fn the_group_describe(
    state: &AppState,
    context: &VerifiedContext,
    record: &GroupRecord,
    collisions: &[mcp::group::Collision],
) -> Result<Value, Failure> {
    let document = the_document(state, &record.digest).await?;
    let descriptor = mcp::Descriptor::of(&document)
        .ok_or_else(|| Failure::unavailable("the descriptor is not a descriptor"))?;
    let resolution = the_resolution(state, context, &descriptor).await?;
    let size_bytes = match &record.size_bytes {
        Some(size) => *size,
        None => {
            // The size of a mirrored document is the size of the asset
            // the synchronization wrote it with. A record whose document
            // is gone is a broken mirror, and the reading does not
            // pretend otherwise.
            let (reader, _) = the_catalog(state)?;
            let parsed = mcp::ServerName::parse(&record.name)
                .expect("the name of a record of the listing is a name");
            let path =
                mcp::mirror::document_path(parsed.namespace(), parsed.name(), &record.version);
            reader
                .asset(
                    context.account().as_str(),
                    mcp::mirror::MIRROR_REPOSITORY_KEY,
                    &path,
                )
                .await
                .map_err(|_| Failure::unavailable("the document of the mirror cannot be read"))?
                .size_bytes
        }
    };
    let mut answer = json!({
        "server": document,
        "digest": record.digest.to_string(),
        "size_bytes": size_bytes,
        "published_at": record.published_at.to_rfc3339(),
        "origin": record.origin,
        "resolution": resolution,
    });
    if let Some(mirror) = &record.mirror {
        // The revision and the references the catalog of origin keeps:
        // who approved the copy, and what this deployment can do with
        // each package of it.
        answer["revision"] = serde_json::to_value(&mirror.approval)
            .expect("the revision is written as it is declared");
        answer["packages"] = serde_json::to_value(&mirror.packages)
            .expect("the package states are written as they are declared");
    }
    if let Some(collision) = collisions
        .iter()
        .find(|collision| collision.name == record.name && collision.version == record.version)
    {
        answer["collision"] =
            serde_json::to_value(collision).expect("the collision is written as it is declared");
    }
    Ok(answer)
}

/// One window of the walk: the records that follow an identity.
struct TheWindow<T> {
    /// The records of the window, in the order of the identity.
    records: Vec<T>,
    /// The identity to continue behind: the last row the catalog handed,
    /// served or not.
    after: Option<(String, String)>,
    /// Whether the catalog may hold more rows behind this window.
    more: bool,
    /// The rows of the catalog this window examined, whatever it served:
    /// the number the budget of the request is spent with.
    examined: usize,
}

/// The window of the private registry: the descriptors that follow an
/// identity, **one page of the catalog at a time**.
///
/// The order is the order of the contract: by name and then by version,
/// and the versions are compared **as text**: that is what the contract
/// says, and a client that sorts them as numbers would disagree with it.
/// The walk asks the catalog for what the window is missing, never for
/// the whole prefix: a catalog beyond the bounds of one listing stays
/// listed, because no window is asked to hold it whole.
///
/// The set is **not** the set of the files that are under `servers/`: it
/// is the set of the files that this registry published as descriptors.
/// A file is one of them when it is at the path of a descriptor **and**
/// carries the coordinates of that descriptor, and that pair is the mark
/// that only the publication of this registry sets: the raw surface
/// names an asset after its own path and its own digest, so a file that
/// another surface wrote cannot carry it, whatever its bytes say. A row
/// that is not one of them is consumed and left behind, and the identity
/// of every consumed row is the one the next window of the walk starts
/// behind: the walk cannot lose or repeat a coordinate, and a row that is
/// not a descriptor never comes back by way of the cursor.
///
/// The allowance is the number of rows the window may examine: the caller
/// decides how many rows this window may spend, so a window that belongs
/// to a member of a group pays the share of the budget of that member and
/// not the whole of it.
async fn the_private_window(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    after: Option<(String, String)>,
    take: usize,
    allowance: usize,
) -> Result<TheWindow<Record>, Failure> {
    let (reader, _) = the_catalog(state)?;
    let mut records: Vec<Record> = Vec::new();
    let mut after = after;
    let mut more = false;
    let mut examined = 0usize;
    while records.len() < take {
        let page = reader
            .assets_page(
                context.account().as_str(),
                &repository.repo_key,
                "servers/",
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
        for asset in page.items {
            after = Some((
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            ));
            if is_a_descriptor(&asset) {
                records.push(Record::of(&asset));
                if records.len() == take {
                    break;
                }
            }
        }
        if handed == 0 || !more || records.len() == take || examined >= allowance {
            break;
        }
    }
    Ok(TheWindow {
        records,
        after,
        more,
        examined,
    })
}

/// The descriptors of one name, read by the identity of the name.
///
/// It is the exact read the versions of one server are served with: the
/// rows of the name, reached through the canonical key of the package,
/// without walking the catalog.
async fn the_records_of_name(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &str,
) -> Result<Vec<Record>, Failure> {
    let (reader, _) = the_catalog(state)?;
    let assets = reader
        .assets_of_package(
            context.account().as_str(),
            &repository.repo_key,
            "servers/",
            name,
        )
        .await
        .map_err(|error| the_catalog_error(&error))?;
    let mut records: Vec<Record> = assets
        .iter()
        .filter(|asset| is_a_descriptor(asset) && asset.coordinates.package_name == name)
        .map(Record::of)
        .collect();
    records.sort_by(|one, other| one.version.cmp(&other.version));
    Ok(records)
}

/// Whether an asset is a descriptor that this registry published.
///
/// The mark is the **pair**: the path of a descriptor and the
/// coordinates of the server it describes. A file that another surface
/// wrote is at a path and carries the coordinates of that path, and the
/// two do not agree.
fn is_a_descriptor(asset: &hodei_catalog::AssetRecord) -> bool {
    let Some((name, version)) = mcp::the_descriptor_at(&asset.asset_path) else {
        return false;
    };
    asset.coordinates.package_name == name && asset.coordinates.package_version == version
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

/// The latest versions the walk has already answered, by name.
///
/// The latest is the one the **rule of the upstream** chooses: two
/// semantic versions are compared as semantic versions, a semantic
/// version always beats one that is not, and two versions that are not
/// semantic are ordered by the moment of their publication. It is not the
/// same thing as the first of the listing: the listing of the versions of
/// a server is ordered by the moment of the publication, and the latest
/// version may not be that first one.
///
/// The latest of a name is read **by the identity**: the rows of the
/// name, reached through the canonical key of the package. A page never
/// needs the latest of the whole catalog to say which of its rows is the
/// latest one, and the walk never reads the name twice.
#[derive(Default)]
struct TheLatest {
    by_name: BTreeMap<String, Option<String>>,
}

impl TheLatest {
    /// The latest version of one name of the private registry.
    async fn of_private(
        &mut self,
        state: &AppState,
        context: &VerifiedContext,
        repository: &RepositoryDescriptor,
        name: &str,
    ) -> Result<Option<String>, Failure> {
        if let Some(latest) = self.by_name.get(name) {
            return Ok(latest.clone());
        }
        let (reader, _) = the_catalog(state)?;
        let assets = reader
            .assets_of_package(
                context.account().as_str(),
                &repository.repo_key,
                "servers/",
                name,
            )
            .await
            .map_err(|error| the_catalog_error(&error))?;
        let latest = mcp::the_latest_versions(assets.iter().map(|asset| {
            (
                asset.coordinates.package_name.as_str(),
                asset.coordinates.package_version.as_str(),
                asset.updated_at,
            )
        }))
        .remove(name);
        self.by_name.insert(name.to_string(), latest.clone());
        Ok(latest)
    }

    /// The latest version of one name of the group.
    async fn of_group(
        &mut self,
        state: &AppState,
        context: &VerifiedContext,
        group: &TheGroup,
        name: &str,
    ) -> Result<Option<String>, Failure> {
        if let Some(latest) = self.by_name.get(name) {
            return Ok(latest.clone());
        }
        let (records, _) = the_group_records_of_name(state, context, group, name).await?;
        let latest = mcp::the_latest_versions(records.iter().map(|record| {
            (
                record.name.as_str(),
                record.version.as_str(),
                record.published_at,
            )
        }))
        .remove(name);
        self.by_name.insert(name.to_string(), latest.clone());
        Ok(latest)
    }

    /// The map of the names the walk answered, for the answers.
    fn the_map(&self) -> BTreeMap<String, String> {
        self.by_name
            .iter()
            .filter_map(|(name, latest)| latest.clone().map(|latest| (name.clone(), latest)))
            .collect()
    }
}

/// Whether a record of the private walk answers what the query asks.
///
/// The filters of the query are decided per record, while the walk runs;
/// the rule of the latest version is asked **by the identity** of the
/// name, never over the whole catalog.
async fn the_record_matches(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    record: &Record,
    query: &mcp::ListQuery,
    latest: &mut TheLatest,
) -> Result<bool, Failure> {
    if let Some(search) = &query.search
        && !record.name.to_lowercase().contains(&search.to_lowercase())
    {
        return Ok(false);
    }
    if let Some(version) = &query.version {
        if version == "latest" {
            let latest_version = latest
                .of_private(state, context, repository, &record.name)
                .await?;
            if latest_version.as_deref() != Some(record.version.as_str()) {
                return Ok(false);
            }
        } else if record.version != *version {
            return Ok(false);
        }
    }
    if let Some(since) = query.updated_since
        && record.published_at < since
    {
        return Ok(false);
    }
    Ok(true)
}

/// The page of records the query asks for, walked from the catalog.
///
/// The handler asks the catalog for **one page**, and the catalog hands
/// one window at a time: the records that follow the cursor of the query,
/// in the order of the identity, filtered as the query asks. The cursor
/// the answer names is the identity of the last served record, and it is
/// named only when the walk knows the catalog holds records behind it: a
/// walk that exhausted the catalog names no continuation. The cursor
/// being the identity and not an offset, the page that follows it starts
/// where the page before stopped, in the same order, whatever was written
/// in between.
async fn the_page_of_records(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    query: &mcp::ListQuery,
) -> Result<(Vec<Record>, Option<mcp::Cursor>, BTreeMap<String, String>), Failure> {
    let mut latest = TheLatest::default();
    let mut records: Vec<Record> = Vec::with_capacity(query.limit);
    let mut after = query
        .cursor
        .as_ref()
        .map(|cursor| (cursor.name.clone(), cursor.version.clone()));
    // The budget of the request, in rows of the catalog: the windows the
    // walk pulls examine rows, and the walk stops asking when the budget
    // is spent — at a window boundary, where the cursor is the frontier
    // the window names. A filter that discards everything cuts the walk
    // before the whole catalog, and the cursor keeps the rest of it
    // reachable, request by request.
    let budget = the_walk_budget(query.limit);
    let mut examined = 0usize;
    let mut next: Option<mcp::Cursor> = None;
    loop {
        let window = the_private_window(
            state,
            context,
            repository,
            after.clone(),
            query.limit,
            budget,
        )
        .await?;
        examined += window.examined;
        let mut consumed = 0usize;
        for record in &window.records {
            consumed += 1;
            if the_record_matches(state, context, repository, record, query, &mut latest).await? {
                records.push(record.clone());
                if records.len() == query.limit {
                    break;
                }
            }
        }
        if consumed < window.records.len() {
            // The page filled before the window was consumed: the rows the
            // window still holds are the ones behind the page.
            next = records
                .last()
                .map(|record| mcp::Cursor::of(&record.name, &record.version));
            break;
        }
        if records.len() == query.limit {
            if window.more {
                next = records
                    .last()
                    .map(|record| mcp::Cursor::of(&record.name, &record.version));
            }
            break;
        }
        // The budget is spent before the page is full: the walk cuts, and
        // the cursor it names is the frontier the window leaves — the
        // identity of the last row it examined, served or not. The page
        // that follows it starts strictly behind that identity, so the
        // walk across requests neither repeats nor skips a row. A walk
        // that spent the budget exactly at the end of the catalog names
        // no continuation: there is nothing behind to reach.
        if examined >= budget && window.more {
            next = window
                .after
                .as_ref()
                .map(|(name, version)| mcp::Cursor::of(name, version));
            break;
        }
        after = window.after.clone();
        if !window.more {
            break;
        }
    }
    // The mark of the latest is a statement about **the names the page
    // serves**, whatever the filter asked: the latest of every returned
    // name is read by the identity, once per name, so the ordinary listing
    // and the exact version filter answer the same mark the `latest`
    // filter does.
    for name in records
        .iter()
        .map(|record| record.name.clone())
        .collect::<BTreeSet<_>>()
    {
        latest.of_private(state, context, repository, &name).await?;
    }
    Ok((records, next, latest.the_map()))
}

/// The answer of a listing: the records and the page they belong to.
///
/// The listing reads the catalog the request addresses: the private
/// registry by default, or the group of the catalogs the `catalog`
/// parameter names. The two listings walk their records with the same
/// cursor and the same filters; the group says, of every record, where
/// it came from. Both ask the catalog for **one page**, and the catalog
/// hands one window of the world at a time.
async fn the_listing(
    state: &AppState,
    context: &VerifiedContext,
    view: Option<TheCatalogView>,
    query: &mcp::ListQuery,
) -> Result<Value, Failure> {
    let Some(view) = view else {
        return Ok(json!({ "servers": [], "metadata": { "count": 0 } }));
    };
    match view {
        TheCatalogView::Registry(repository) => {
            the_decision(state, context, &repository)?;
            let (page, next, latest) =
                the_page_of_records(state, context, &repository, query).await?;
            let mut servers = Vec::with_capacity(page.len());
            for record in &page {
                let document = the_document(state, &record.digest).await?;
                servers.push(the_server_response(record, &document, &latest));
            }
            Ok(the_listing_answer(servers, next))
        }
        TheCatalogView::Group(group) => {
            let (page, collisions, next, latest) =
                the_group_page(state, context, &group, query).await?;
            let mut servers = Vec::with_capacity(page.len());
            for record in &page {
                let document = the_document(state, &record.digest).await?;
                servers.push(the_group_item(record, &document, &latest, &collisions));
            }
            Ok(the_listing_answer(servers, next))
        }
    }
}

/// The document of a listing: the page of servers and the metadata that
/// names the cursor of continuation, when the walk knows there is more.
fn the_listing_answer(servers: Vec<Value>, next: Option<mcp::Cursor>) -> Value {
    let mut metadata = json!({ "count": servers.len() });
    if let Some(cursor) = next {
        metadata["nextCursor"] = Value::String(cursor.as_str());
    }
    json!({ "servers": servers, "metadata": metadata })
}

/// The decision of Cedar over the registry of the account.
///
/// The action is the one of the content: a listing says what is inside.
fn the_decision(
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

/// The document of a descriptor, read from the content store.
async fn the_document(state: &AppState, digest: &ContentDigest) -> Result<Value, Failure> {
    let store = state
        .content_store
        .as_ref()
        .ok_or_else(|| Failure::unavailable("the content store is not configured"))?;
    let bytes = store
        .get(digest)
        .await
        .map_err(|_| Failure::unavailable("the content of the descriptor cannot be read"))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::unavailable("the content of the descriptor is not a document"))
}

/// The answer of a record: the document and the metadata of the registry.
fn the_server_response(
    record: &Record,
    document: &Value,
    latest: &BTreeMap<String, String>,
) -> Value {
    let moment = record.published_at.to_rfc3339();
    json!({
        "server": document,
        "_meta": {
            REGISTRY_META: {
                "status": "active",
                "statusChangedAt": moment,
                "publishedAt": moment,
                "updatedAt": moment,
                "isLatest": latest.get(&record.name) == Some(&record.version),
            }
        }
    })
}

// ---------------------------------------------------------------------------
// The read surface
// ---------------------------------------------------------------------------

/// `GET /v0.1/ping`
///
/// The liveness of the registry. It says nothing about the account and
/// nothing about the content, and it needs no credential.
pub async fn ping() -> Json<Value> {
    Json(json!({ "pong": true }))
}

/// `GET /v0.1/version`
///
/// The version of the registry.
///
/// The build of this deployment does not carry the commit it was made
/// from, and the registry says so instead of inventing one.
pub async fn version() -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "git_commit": "unknown",
        "build_time": "unknown",
    }))
}

/// `GET /v0.1/servers`
///
/// The listing of the descriptors of the account.
pub async fn list_servers(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ListingParameters>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let Query(parameters) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let query = parameters.the_query()?;
    let view = the_catalog_view(&state, &context, parameters.catalog.as_deref()).await?;
    let listing = the_listing(&state, &context, view, &query).await?;
    Ok(Json(listing))
}

/// `GET /v0.1/servers/{name}/versions`
///
/// The versions of one server.
///
/// The order is the order of the contract: **the most recent first**
/// (`ORDER BY published_at DESC`). The versions are not compared as
/// texts here: `10.0.0` is not older than `2.0.0`, it was published
/// later.
///
/// A server that does not exist is a `404`, as in the upstream: a client
/// of the contract has to be able to tell "this server does not exist"
/// from "this server has no versions", and the upstream answers the first
/// with `404 "Server not found"`.
pub async fn list_versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<ListingParameters>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let Path(name) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let Query(parameters) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let name = the_server_name(&name)?;
    match the_catalog_view(&state, &context, parameters.catalog.as_deref()).await? {
        None => Err(Failure::not_found(SERVER_NOT_FOUND)),
        Some(TheCatalogView::Registry(repository)) => {
            the_decision(&state, &context, &repository)?;
            // The versions of one name are an exact read: the rows of the
            // name, reached through the canonical key of the package. The
            // rule of the latest is asked with the same read.
            let records = the_records_of_name(&state, &context, &repository, name.as_str()).await?;
            if records.is_empty() {
                return Err(Failure::not_found(SERVER_NOT_FOUND));
            }
            let mut latest = TheLatest::default();
            let latest_version = latest
                .of_private(&state, &context, &repository, name.as_str())
                .await?;
            let latest = match latest_version {
                Some(version) => BTreeMap::from([(name.as_str().to_string(), version)]),
                None => BTreeMap::new(),
            };
            let mut versions: Vec<&Record> = records.iter().collect();
            // The most recent first, and the version settles the tie: two
            // versions published in the same instant are ordered by their text,
            // so that the answer is the same for every client.
            versions.sort_by(|one, other| {
                other
                    .published_at
                    .cmp(&one.published_at)
                    .then_with(|| one.version.cmp(&other.version))
            });
            let mut servers = Vec::new();
            for record in versions {
                let document = the_document(&state, &record.digest).await?;
                servers.push(the_server_response(record, &document, &latest));
            }
            let metadata = json!({ "count": servers.len() });
            Ok(Json(json!({ "servers": servers, "metadata": metadata })))
        }
        Some(TheCatalogView::Group(group)) => {
            let (records, collisions) =
                the_group_records_of_name(&state, &context, &group, name.as_str()).await?;
            if records.is_empty() {
                return Err(Failure::not_found(SERVER_NOT_FOUND));
            }
            let latest = mcp::the_latest_versions(records.iter().map(|record| {
                (
                    record.name.as_str(),
                    record.version.as_str(),
                    record.published_at,
                )
            }));
            let mut versions: Vec<&GroupRecord> = records.iter().collect();
            versions.sort_by(|one, other| {
                other
                    .published_at
                    .cmp(&one.published_at)
                    .then_with(|| one.version.cmp(&other.version))
            });
            let mut servers = Vec::new();
            for record in versions {
                let document = the_document(&state, &record.digest).await?;
                servers.push(the_group_item(record, &document, &latest, &collisions));
            }
            let metadata = json!({ "count": servers.len() });
            Ok(Json(json!({ "servers": servers, "metadata": metadata })))
        }
    }
}

/// `GET /v0.1/servers/{name}/versions/{version}`
///
/// One version of one server. The version `latest` is the one that the
/// rule of the upstream chooses (see [`the_latest`]).
///
/// A server or a version that does not exist is a `404 "Server not
/// found"`, as in the upstream: the upstream answers the two cases with
/// the same message, and a client of the contract reads the status and
/// not the prose.
pub async fn get_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<ListingParameters>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let Path((name, version)) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let Query(parameters) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let name = the_server_name(&name)?;
    let view = the_catalog_view(&state, &context, parameters.catalog.as_deref()).await?;
    let Some(view) = view else {
        return Err(Failure::not_found(SERVER_NOT_FOUND));
    };
    match view {
        TheCatalogView::Registry(repository) => {
            the_decision(&state, &context, &repository)?;
            // The exact read of the name: the version asked for is found
            // among the rows of that name, and the rule of the latest is
            // asked with the same read.
            let records = the_records_of_name(&state, &context, &repository, name.as_str()).await?;
            let mut latest = TheLatest::default();
            let latest_version = latest
                .of_private(&state, &context, &repository, name.as_str())
                .await?;
            let latest = match latest_version {
                Some(version) => BTreeMap::from([(name.as_str().to_string(), version)]),
                None => BTreeMap::new(),
            };
            let wanted = if version == "latest" {
                latest.get(name.as_str()).cloned()
            } else {
                Some(version.clone())
            };
            let Some(wanted) = wanted else {
                return Err(Failure::not_found(SERVER_NOT_FOUND));
            };
            let record = records
                .iter()
                .find(|record| record.name == name.as_str() && record.version == wanted)
                .ok_or_else(|| Failure::not_found(SERVER_NOT_FOUND))?;
            let document = the_document(&state, &record.digest).await?;
            Ok(Json(the_server_response(record, &document, &latest)))
        }
        TheCatalogView::Group(group) => {
            let (records, collisions) =
                the_group_records_of_name(&state, &context, &group, name.as_str()).await?;
            let latest = mcp::the_latest_versions(records.iter().map(|record| {
                (
                    record.name.as_str(),
                    record.version.as_str(),
                    record.published_at,
                )
            }));
            let wanted = if version == "latest" {
                latest.get(name.as_str()).cloned()
            } else {
                Some(version.clone())
            };
            let Some(wanted) = wanted else {
                return Err(Failure::not_found(SERVER_NOT_FOUND));
            };
            let record = records
                .iter()
                .find(|record| record.name == name.as_str() && record.version == wanted)
                .ok_or_else(|| Failure::not_found(SERVER_NOT_FOUND))?;
            let document = the_document(&state, &record.digest).await?;
            Ok(Json(the_group_item(
                record,
                &document,
                &latest,
                &collisions,
            )))
        }
    }
}

/// `GET /api/v1/mcp/servers/{name}/versions/{version}`
///
/// The Hodei view of a descriptor: the document, the digest it has and
/// the verdict of the registry about what it points at.
///
/// It is the answer that says **where** the packages of the descriptor
/// really are: the ones this deployment hosts are named with the
/// repository that holds them and with their digest, and the ones that
/// live elsewhere are said to live elsewhere.
pub async fn describe(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<CatalogSelection>, QueryRejection>,
) -> Result<Json<Value>, Failure> {
    let Path((name, version)) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let Query(selection) = query.map_err(|rejection| the_malformed("query", rejection))?;
    let context = authenticate(&state, &headers).await?;
    let name = the_server_name(&name)?;
    let view = the_catalog_view(&state, &context, selection.catalog.as_deref()).await?;
    let Some(view) = view else {
        return Err(Failure::not_found("there is no such server"));
    };
    match view {
        TheCatalogView::Registry(repository) => {
            the_decision(&state, &context, &repository)?;
            // The exact read of the name: the version asked for is found
            // among the rows of that name, and the rule of the latest is
            // asked with the same read.
            let records = the_records_of_name(&state, &context, &repository, name.as_str()).await?;
            let mut latest = TheLatest::default();
            let latest_version = latest
                .of_private(&state, &context, &repository, name.as_str())
                .await?;
            let latest = match latest_version {
                Some(version) => BTreeMap::from([(name.as_str().to_string(), version)]),
                None => BTreeMap::new(),
            };
            let wanted = if version == "latest" {
                latest.get(name.as_str()).cloned()
            } else {
                Some(version.clone())
            };
            let Some(wanted) = wanted else {
                return Err(Failure::not_found("there is no such version"));
            };
            let record = records
                .iter()
                .find(|record| record.name == name.as_str() && record.version == wanted)
                .ok_or_else(|| Failure::not_found("there is no such version"))?;
            let document = the_document(&state, &record.digest).await?;
            let descriptor = mcp::Descriptor::of(&document)
                .ok_or_else(|| Failure::unavailable("the descriptor is not a descriptor"))?;
            let resolution = the_resolution(&state, &context, &descriptor).await?;
            Ok(Json(json!({
                "server": document,
                "digest": record.digest.to_string(),
                "size_bytes": record.size_bytes,
                "published_at": record.published_at.to_rfc3339(),
                "origin": { "catalog": "private" },
                "resolution": resolution,
            })))
        }
        TheCatalogView::Group(group) => {
            // Cedar was already asked about the group when the view was
            // resolved: the decision over the group is the same one
            // question with the same action, and it was answered before
            // any record was read.
            let (records, collisions) =
                the_group_records_of_name(&state, &context, &group, name.as_str()).await?;
            let latest = mcp::the_latest_versions(records.iter().map(|record| {
                (
                    record.name.as_str(),
                    record.version.as_str(),
                    record.published_at,
                )
            }));
            let wanted = if version == "latest" {
                latest.get(name.as_str()).cloned()
            } else {
                Some(version.clone())
            };
            let Some(wanted) = wanted else {
                return Err(Failure::not_found("there is no such version"));
            };
            let record = records
                .iter()
                .find(|record| record.name == name.as_str() && record.version == wanted)
                .ok_or_else(|| Failure::not_found("there is no such version"))?;
            let answer = the_group_describe(&state, &context, record, &collisions).await?;
            Ok(Json(answer))
        }
    }
}

/// `POST /v0.1/validate`
///
/// The validation of a document that is not published: the same rules the
/// publication applies, and nothing is written.
///
/// The answer carries **two** verdicts, because they are two different
/// questions: `valid` says whether the document is a `server.json` of the
/// contract of the upstream registry, and `publishable` says whether this
/// registry would accept it, which is a stricter thing: the profile of
/// the publication is closed.
pub async fn validate(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Json<Value>, Failure> {
    let _context = authenticate(&state, &headers).await?;
    let document = the_body(request).await?;
    let issues = mcp::schema::validate(&document);
    let profile_issues = mcp::profile::check(&document);
    Ok(Json(json!({
        "valid": issues.is_empty(),
        "issues": issues,
        "publishable": profile_issues.is_empty(),
        "profile_issues": profile_issues,
    })))
}

/// The name of a server, as it arrives in the path.
///
/// The path carries it percent-encoded (`io.github.user%2Fweather`), and
/// the router hands it over decoded. It is read as a name and not as a
/// path: a name that walks up the tree is refused before it is used to
/// build anything.
fn the_server_name(name: &str) -> Result<mcp::ServerName, Failure> {
    mcp::ServerName::parse(name).map_err(|error| {
        Failure::bad_request(format!("the name of the server is not valid: {error}"))
    })
}

/// The `400` of a request that the extractor could not read.
///
/// The extractors of axum answer a `400` in **plain text** when they
/// refuse a request, and plain text is not the dialect of this surface:
/// the surface answers `application/problem+json` (RFC 9457) always. The
/// rejection is taken as a `Result` and translated here, so that the door
/// of the extractor is closed and the contract can say **one** thing about
/// the `400`.
fn the_malformed(what: &str, rejection: impl std::fmt::Display) -> Failure {
    Failure::bad_request(format!(
        "the {what} of the request is not valid: {rejection}"
    ))
}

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

/// The body of the request, as a document.
async fn the_body(request: axum::extract::Request<Body>) -> Result<Value, Failure> {
    let bytes = axum::body::to_bytes(request.into_body(), MAX_DOCUMENT_BYTES)
        .await
        .map_err(|_| Failure::bad_request("the body could not be read"))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::bad_request("the body is not a JSON document"))
}

// ---------------------------------------------------------------------------
// The administrative publication
// ---------------------------------------------------------------------------

/// `PUT /api/v1/mcp/servers/{name}/versions/{version}`
///
/// The publication of one version of one server.
///
/// The administrative gate has already decided that the caller may
/// publish; what is left is the content of the publication: the document
/// has to be a document of the contract, its name and its version have to
/// be the ones of the path, it has to fit the **closed profile** of this
/// registry, its namespace has to be the one of the account, and the
/// packages it points at have to be really there.
///
/// Nothing is written before every one of those checks has passed.
pub async fn publish(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    path: Result<Path<(String, String)>, PathRejection>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<(StatusCode, Json<Value>), Failure> {
    let Path((name, version)) = path.map_err(|rejection| the_malformed("path", rejection))?;
    let correlation = correlation_id(&headers, &state.identity);
    let name = the_server_name(&name)?;
    if !mcp::version_is_sane(&version) {
        return Err(Failure::bad_request(
            "the version of the path is not a version and not a range",
        ));
    }
    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();

    let document = the_body(request).await?;

    // The profile is closed: only the controlled values and the reference
    // slots it declares are accepted, and a document that carries anything
    // else is refused before anything is written.
    let profile_issues = mcp::profile::check(&document);
    if !profile_issues.is_empty() {
        record_audit(
            &state,
            &actor,
            &account,
            "mcp.publish",
            name.as_str(),
            AuditResult::Denied,
            &correlation,
        );
        return Err(Failure::unprocessable(
            "the document does not fit the closed publication profile of this registry",
            profile_issues,
        ));
    }

    // The name and the version of the path are the ones of the document.
    // The profile has already said that both are there and that they are
    // texts.
    let document_name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let document_version = document
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if document_name != name.as_str() {
        return Err(Failure::bad_request(
            "the name of the document is not the name of the path",
        ));
    }
    if document_version != version {
        return Err(Failure::bad_request(
            "the version of the document is not the version of the path",
        ));
    }

    // The namespace belongs to the account.
    let namespace = mcp::namespace_of_account(&account).ok_or_else(|| {
        Failure::forbidden("the account has no namespace of its own in this registry")
    })?;
    if name.namespace() != namespace {
        record_audit(
            &state,
            &actor,
            &account,
            "mcp.publish",
            name.as_str(),
            AuditResult::Denied,
            &correlation,
        );
        return Err(Failure::forbidden(format!(
            "the namespace {} is not the namespace of the account",
            name.namespace()
        )));
    }

    // The document the registry stores is the one it composes: the values
    // the profile accepted and nothing else. The publisher's bytes are
    // never stored.
    let composed = mcp::profile::the_document(
        name.as_str(),
        &version,
        &mcp::profile::the_description(name.as_str()),
        document.get("websiteUrl").and_then(Value::as_str),
        &the_list(&document, "packages"),
        &the_list(&document, "remotes"),
    );

    // The document that is stored is a document of the contract, or it is
    // nothing: the contract is checked on the composed document, which is
    // the one that is stored and the one that is served.
    let issues = mcp::schema::validate(&composed);
    if !issues.is_empty() {
        record_audit(
            &state,
            &actor,
            &account,
            "mcp.publish",
            name.as_str(),
            AuditResult::Denied,
            &correlation,
        );
        return Err(Failure::unprocessable(
            "the document is not a server.json of the contract",
            issues,
        ));
    }
    let descriptor = mcp::Descriptor::of(&composed)
        .ok_or_else(|| Failure::unprocessable("the document is not a descriptor", Vec::new()))?;

    // The packages are resolved **before** the registry of the account is
    // created: a publication that is refused leaves nothing behind it, not
    // even a repository that was created for it.
    let resolution = the_resolution(&state, &context, &descriptor).await?;
    let repository = the_registry_of(&state, &context).await?;

    // The bytes that are stored are the canonical ones: the document
    // composed and written back. Two publications of the same descriptor
    // have the same digest, and the digest is the identity of what is
    // stored.
    let canonical = mcp::canonical_bytes(&composed);
    let digest = ContentDigest::of_bytes(&canonical);
    let asset_path = mcp::asset_path(name.namespace(), name.name(), &version);

    // The publication is immutable: a version that is already published
    // with another document is a conflict, and a version that is already
    // published with **this** document is not a new publication.
    let current = the_current_asset(&state, &context, &repository, &asset_path).await?;
    if let Some(current) = current.as_ref()
        && current.digest != digest
    {
        return Err(Failure::conflict(
            "that version is already published with another document",
        ));
    }

    if current.is_none() {
        write_the_content(&state, &account, &canonical, digest.clone()).await?;
        let publication = Publication {
            repository: repository.repo_key.clone(),
            asset_path: asset_path.clone(),
            coordinates: PackageCoordinates {
                package_name: descriptor.name.clone(),
                package_version: descriptor.version.clone(),
            },
            digest: digest.clone(),
            size_bytes: canonical.len() as u64,
            tags: Vec::new(),
            actor: actor.clone(),
            correlation_id: correlation.clone(),
            overwrite: false,
            precondition: None,
            subject: None,
        };
        let (_, writer) = the_catalog(&state)?;
        writer
            .publish(&account, publication)
            .await
            .map_err(|error| the_catalog_error(&error))?;
    }

    record_audit(
        &state,
        &actor,
        &account,
        "mcp.publish",
        name.as_str(),
        AuditResult::Allowed,
        &correlation,
    );

    let published_at = current
        .map(|asset| asset.updated_at)
        .unwrap_or_else(|| state.identity.now());
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "server": composed,
            "digest": digest.to_string(),
            "size_bytes": canonical.len(),
            "published_at": published_at.to_rfc3339(),
            "resolution": resolution,
        })),
    ))
}

/// The list of a property of a document, or an empty list.
fn the_list(document: &Value, property: &str) -> Vec<Value> {
    document
        .get(property)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The registry of the account, created when it does not exist.
///
/// The repository of the descriptors is a repository of the account, and
/// it is created with the same permission that creates any repository:
/// the administrative gate says that the caller may publish, and the
/// catalog says that creating a repository is its own act.
async fn the_registry_of(
    state: &AppState,
    context: &VerifiedContext,
) -> Result<RepositoryDescriptor, Failure> {
    if let Some(repository) = the_registry(state, context).await? {
        return Ok(repository);
    }
    let account = context.account().as_str();
    let hrn = repository_hrn(
        "hodei",
        "artifacts",
        DEFAULT_REGION,
        account,
        mcp::REGISTRY_REPOSITORY_KEY,
    );
    let outcome = state
        .authorize_resource
        .execute_canonical(context.clone(), crate::actions::create_repository(), &hrn)
        .map_err(|_| Failure::unavailable("the authorization cannot be asked"))?;
    if !outcome.allows_access() {
        return Err(Failure::forbidden(
            "the permission to create the registry of the account was denied",
        ));
    }
    let now = state.identity.now();
    let descriptor = RepositoryDescriptor {
        hrn,
        account: account.to_string(),
        repo_key: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
        format: RepositoryFormat::Raw,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig::new(DigestScope::Global),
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

/// The asset that is at the path, if there is one.
async fn the_current_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
) -> Result<Option<hodei_catalog::AssetRecord>, Failure> {
    let (reader, _) = the_catalog(state)?;
    match reader
        .asset(context.account().as_str(), &repository.repo_key, asset_path)
        .await
    {
        Ok(asset) => Ok(Some(asset)),
        Err(CatalogError::Missing { .. }) => Ok(None),
        Err(error) => Err(the_catalog_error(&error)),
    }
}

/// The content of the descriptor, written in the content store.
async fn write_the_content(
    state: &AppState,
    account: &str,
    canonical: &[u8],
    digest: ContentDigest,
) -> Result<(), Failure> {
    let body = Body::from(canonical.to_vec());
    crate::resolution::write_the_content(state, account, body, Some(digest), None)
        .await
        .map(|_| ())
        .map_err(|error| Failure::unavailable(format!("the content cannot be written: {error:?}")))
}

// ---------------------------------------------------------------------------
// The resolution of the packages
// ---------------------------------------------------------------------------

/// The verdict of the registry about the packages of a descriptor.
///
/// The mirror of the upstream reuses it: a package that this deployment
/// hosts is **hosted**, with its repository and its digest, and a package
/// that lives elsewhere is a **reference**.
pub(crate) async fn the_resolution(
    state: &AppState,
    context: &VerifiedContext,
    descriptor: &mcp::Descriptor,
) -> Result<mcp::Resolution, Failure> {
    let public_base_url = state.public_url.public_base_url();
    let mut packages = Vec::with_capacity(descriptor.packages.len());
    for package in &descriptor.packages {
        packages.push(the_package(state, context, package, public_base_url.as_deref()).await?);
    }
    let remotes = descriptor
        .document
        .get("remotes")
        .and_then(Value::as_array)
        .map(|remotes| {
            remotes
                .iter()
                .filter_map(|remote| {
                    let url = remote.get("url")?.as_str()?.to_string();
                    Some(mcp::RemoteResolution {
                        transport: remote
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        url,
                        kind: "remote_http".to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(mcp::Resolution { packages, remotes })
}

/// The verdict of the registry about one package.
async fn the_package(
    state: &AppState,
    context: &VerifiedContext,
    package: &mcp::Package,
    public_base_url: Option<&str>,
) -> Result<mcp::PackageResolution, Failure> {
    let external = || mcp::PackageResolution {
        registry_type: package.registry_type.clone(),
        identifier: package.identifier.clone(),
        version: package.version.clone(),
        file_sha256: package.file_sha256.clone(),
        hosting: mcp::Hosting::External,
        digest_verified: false,
    };

    // MCPB identifiers are direct download URLs; other ecosystems identify
    // their registry separately from the package name.
    let address = if package.registry_type.eq_ignore_ascii_case("mcpb") {
        Some(package.identifier.as_str())
    } else {
        package.registry_base_url.as_deref()
    };
    let Some(base_url) = address else {
        return Ok(external());
    };
    if !mcp::address_is_ours(base_url, public_base_url) {
        return Ok(external());
    }
    let Some(format) = the_format_of(&package.registry_type) else {
        return Ok(external());
    };

    // A package of this deployment is published with its version and its
    // digest: without them there is nothing to check and nothing to
    // guarantee to whoever downloads it.
    let Some(version) = package.version.as_deref() else {
        return Err(Failure::unprocessable(
            format!(
                "the package {} does not declare the version it points at",
                package.identifier
            ),
            Vec::new(),
        ));
    };
    let Some(declared) = package.file_sha256.as_deref() else {
        return Err(Failure::unprocessable(
            format!(
                "the package {} does not declare the digest of the file it points at",
                package.identifier
            ),
            Vec::new(),
        ));
    };

    let (repository_key, digest) = the_artifact_of(state, context, package, format, version)
        .await?
        .ok_or_else(|| {
            Failure::unprocessable(
                format!(
                    "the package {} does not exist in this deployment with the version {version}",
                    package.identifier
                ),
                Vec::new(),
            )
        })?;

    if !digest.eq_ignore_ascii_case(declared) {
        return Err(Failure::unprocessable(
            format!(
                "the digest of the package {} is not the digest the descriptor declares",
                package.identifier
            ),
            Vec::new(),
        ));
    }

    Ok(mcp::PackageResolution {
        registry_type: package.registry_type.clone(),
        identifier: package.identifier.clone(),
        version: package.version.clone(),
        file_sha256: package.file_sha256.clone(),
        hosting: mcp::Hosting::Hosted {
            repository: repository_key,
            digest: digest.to_string(),
        },
        digest_verified: true,
    })
}

/// The format of the deployment that serves a kind of package.
///
/// The enumeration is the one of the catalog, so that the profile of the
/// publication and the resolution of the packages speak about the same
/// registries.
fn the_format_of(registry_type: &str) -> Option<RepositoryFormat> {
    mcp::the_format_of(registry_type)
}

/// The artifact of the deployment that a package points at.
///
/// It returns the repository that holds it and the digest it has. A
/// package that is not there is `None`: the registry does not invent an
/// artifact.
async fn the_artifact_of(
    state: &AppState,
    context: &VerifiedContext,
    package: &mcp::Package,
    format: RepositoryFormat,
    version: &str,
) -> Result<Option<(String, String)>, Failure> {
    let account = context.account().as_str();
    match format {
        RepositoryFormat::PyPi => {
            let Some(url) = package
                .registry_base_url
                .as_deref()
                .and_then(|value| url::Url::parse(value).ok())
            else {
                return Ok(None);
            };
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Ok(None);
            }
            let parts: Vec<_> = url.path().trim_end_matches('/').split('/').collect();
            let ["", "pypi", repository_key, "simple"] = parts.as_slice() else {
                return Ok(None);
            };
            if repository_key.is_empty() {
                return Ok(None);
            }
            let Ok(project) = hodei_catalog::pypi::ProjectName::parse(&package.identifier) else {
                return Ok(None);
            };
            let Some(declared) = package.file_sha256.as_deref() else {
                return Ok(None);
            };
            let (reader, _) = the_catalog(state)?;
            let repository = match reader.repository(account, repository_key).await {
                Ok(repository) if repository.format == RepositoryFormat::PyPi => repository,
                Ok(_) | Err(CatalogError::Missing { .. }) => return Ok(None),
                Err(error) => return Err(the_catalog_error(&error)),
            };
            if the_permitted(state, context, vec![repository.clone()])?.is_empty() {
                return Err(Failure::forbidden(
                    "the permission to read the package was denied",
                ));
            }
            let digest = super::pypi::verified_distribution(
                state,
                context,
                &repository,
                &project,
                version,
                declared,
            )
            .await
            .map_err(|error| {
                let (status, _) = error.status_and_message();
                if status == StatusCode::FORBIDDEN {
                    Failure::forbidden("the permission to read the package was denied")
                } else {
                    Failure::unavailable("the PyPI distribution could not be verified")
                }
            })?;
            Ok(digest.map(|digest| ((*repository_key).to_string(), digest)))
        }
        RepositoryFormat::Npm => {
            let Some(repository_key) = the_npm_repository_of_the_address(package) else {
                return Ok(None);
            };
            let Ok(name) = hodei_catalog::npm::PackageName::parse(&package.identifier, false)
            else {
                return Ok(None);
            };
            let asset_path = name.tarball_path(version);
            if hodei_catalog::npm::route(&asset_path).is_err() {
                return Ok(None);
            }
            let (reader, _) = the_catalog(state)?;
            let repository = match reader.repository(account, &repository_key).await {
                Ok(repository) if repository.format == RepositoryFormat::Npm => repository,
                Ok(_) | Err(CatalogError::Missing { .. }) => return Ok(None),
                Err(error) => return Err(the_catalog_error(&error)),
            };
            if the_permitted(state, context, vec![repository])?.is_empty() {
                return Err(Failure::forbidden(
                    "the permission to read the package was denied",
                ));
            }
            match reader.asset(account, &repository_key, &asset_path).await {
                Ok(asset)
                    if asset.coordinates.package_name == package.identifier
                        && asset.coordinates.package_version == version =>
                {
                    Ok(Some((repository_key, asset.digest.value.clone())))
                }
                Ok(_) | Err(CatalogError::Missing { .. }) => Ok(None),
                Err(error) => Err(the_catalog_error(&error)),
            }
        }
        // An image is the repository itself: the OCI surface names the
        // repository after the image.
        RepositoryFormat::Oci => {
            let Some(url) = package
                .registry_base_url
                .as_deref()
                .and_then(|value| url::Url::parse(value).ok())
            else {
                return Ok(None);
            };
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || !matches!(url.path(), "/" | "/v2" | "/v2/")
            {
                return Ok(None);
            }
            let (reader, _) = the_catalog(state)?;
            let repository = match reader.repository(account, &package.identifier).await {
                Ok(repository) if repository.format == RepositoryFormat::Oci => repository,
                Ok(_) | Err(CatalogError::Missing { .. }) => return Ok(None),
                Err(error) => return Err(the_catalog_error(&error)),
            };
            if the_permitted(state, context, vec![repository])?.is_empty() {
                return Err(Failure::forbidden(
                    "the permission to read the package was denied",
                ));
            }
            let asset_path = format!("manifests/{version}");
            let asset = match reader
                .asset(account, &package.identifier, &asset_path)
                .await
            {
                Ok(asset) => asset,
                Err(CatalogError::Missing { .. }) => {
                    let tag = match reader.tag(account, &package.identifier, version).await {
                        Ok(tag) => tag,
                        Err(CatalogError::Missing { .. }) => return Ok(None),
                        Err(error) => return Err(the_catalog_error(&error)),
                    };
                    match reader
                        .asset(
                            account,
                            &package.identifier,
                            &format!("manifests/{}", tag.coordinates.package_version),
                        )
                        .await
                    {
                        Ok(asset) => asset,
                        Err(CatalogError::Missing { .. }) => return Ok(None),
                        Err(error) => return Err(the_catalog_error(&error)),
                    }
                }
                Err(error) => return Err(the_catalog_error(&error)),
            };
            Ok(Some((
                package.identifier.clone(),
                asset.digest.value.clone(),
            )))
        }
        // A bundle is a file at a path of a raw repository.
        RepositoryFormat::Raw => {
            let Some(target) = the_raw_target_of_the_address(package) else {
                return Ok(None);
            };
            let (reader, _) = the_catalog(state)?;
            let repository = match reader.repository(account, &target.repository).await {
                Ok(repository) if repository.format == RepositoryFormat::Raw => repository,
                Ok(_) | Err(CatalogError::Missing { .. }) => return Ok(None),
                Err(error) => return Err(the_catalog_error(&error)),
            };
            if the_permitted(state, context, vec![repository])?.is_empty() {
                return Err(Failure::forbidden(
                    "the permission to read the package was denied",
                ));
            }
            match reader
                .asset(account, &target.repository, &target.asset_path)
                .await
            {
                // Raw publication records the digest as its catalog version, not
                // an authenticated association to the declared MCPB version.
                Ok(_) => Err(Failure::unprocessable(
                    "the MCPB version cannot be verified against a Raw artifact",
                    Vec::new(),
                )),
                Err(CatalogError::Missing { .. }) => Ok(None),
                Err(error) => Err(the_catalog_error(&error)),
            }
        }
        RepositoryFormat::Cargo | RepositoryFormat::NuGet => {
            let Some(url) = package
                .registry_base_url
                .as_deref()
                .and_then(|value| url::Url::parse(value).ok())
            else {
                return Ok(None);
            };
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Ok(None);
            }
            let parts: Vec<_> = url.path().split('/').collect();
            let repository_key = match (format, parts.as_slice()) {
                (RepositoryFormat::Cargo, ["", "cargo", key] | ["", "cargo", key, ""]) => *key,
                (
                    RepositoryFormat::NuGet,
                    ["", "nuget", key]
                    | ["", "nuget", key, ""]
                    | ["", "nuget", key, "v3", "index.json"],
                ) => *key,
                _ => return Ok(None),
            };
            if !crate::raw::path::valid_repository_name(repository_key) {
                return Ok(None);
            }
            let (reader, _) = the_catalog(state)?;
            let repository = match reader.repository(account, repository_key).await {
                Ok(repository) if repository.format == format => repository,
                Ok(_) | Err(CatalogError::Missing { .. }) => return Ok(None),
                Err(error) => return Err(the_catalog_error(&error)),
            };
            if the_permitted(state, context, vec![repository.clone()])?.is_empty() {
                return Err(Failure::forbidden(
                    "the permission to read the package was denied",
                ));
            }
            if repository.mode != RepositoryMode::Hosted {
                return Err(Failure::unprocessable(
                    "verification of Cargo and NuGet proxy or group repositories is not supported",
                    Vec::new(),
                ));
            }
            let (asset_path, expected_name, expected_version) = match format {
                RepositoryFormat::Cargo => {
                    let Ok(name) = hodei_catalog::cargo::normalize(&package.identifier) else {
                        return Ok(None);
                    };
                    if !hodei_catalog::cargo::valid_version(version) {
                        return Ok(None);
                    }
                    if hodei_catalog::cargo::Route::parse(&format!(
                        "api/v1/crates/{name}/{version}/download"
                    ))
                    .is_err()
                    {
                        return Ok(None);
                    }
                    (
                        format!("{name}/-/{name}-{version}.crate"),
                        name,
                        version.to_string(),
                    )
                }
                RepositoryFormat::NuGet => {
                    if hodei_catalog::nuget::valid_id(&package.identifier).is_err() {
                        return Ok(None);
                    }
                    let name = hodei_catalog::nuget::normalize_id(&package.identifier);
                    let Some(version) = hodei_catalog::nuget::normalize_version(version) else {
                        return Ok(None);
                    };
                    (
                        hodei_catalog::nuget::package_asset_path(&name, &version),
                        name,
                        version,
                    )
                }
                _ => unreachable!(),
            };
            match reader.asset(account, repository_key, &asset_path).await {
                Ok(asset)
                    if asset.coordinates.package_name == expected_name
                        && asset.coordinates.package_version == expected_version =>
                {
                    Ok(Some((
                        repository_key.to_string(),
                        asset.digest.value.clone(),
                    )))
                }
                Ok(_) | Err(CatalogError::Missing { .. }) => Ok(None),
                Err(error) => Err(the_catalog_error(&error)),
            }
        }
        _ => Ok(None),
    }
}

fn the_npm_repository_of_the_address(package: &mcp::Package) -> Option<String> {
    let url = url::Url::parse(package.registry_base_url.as_deref()?).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path().strip_prefix("/npm/")?;
    let repository = path.strip_suffix('/').unwrap_or(path);
    if !crate::raw::path::valid_repository_name(repository) {
        return None;
    }
    Some(repository.to_string())
}

/// Resolve precisely the same repository and asset path as the raw surface.
fn the_raw_target_of_the_address(package: &mcp::Package) -> Option<crate::raw::path::RawTarget> {
    let url = url::Url::parse(&package.identifier).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    crate::raw::path::the_target(url.path()).ok()
}

/// The repositories the principal may read.
fn the_permitted(
    state: &AppState,
    context: &VerifiedContext,
    repositories: Vec<RepositoryDescriptor>,
) -> Result<Vec<RepositoryDescriptor>, Failure> {
    let mut permitted = Vec::with_capacity(repositories.len());
    for repository in repositories {
        let outcome = state
            .authorize_resource
            .execute_repository(
                context.clone(),
                crate::actions::download_asset(),
                &repository,
            )
            .map_err(|_| Failure::unavailable("the authorization cannot be asked"))?;
        match outcome {
            hodei_authz::AuthorizationOutcome::Permit => permitted.push(repository),
            hodei_authz::AuthorizationOutcome::Deny(_) => {}
            hodei_authz::AuthorizationOutcome::Indeterminate(_) => {
                return Err(Failure::unavailable("the authorization cannot be asked"));
            }
        }
    }
    Ok(permitted)
}
