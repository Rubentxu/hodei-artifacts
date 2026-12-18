//! HTTP Handlers for Hodei Artifacts API
//!
//! This module contains all HTTP request handlers organized by domain.
//! Each handler is responsible for:
//! - Extracting request data and validating it
//! - Calling the appropriate use case
//! - Mapping results to HTTP responses
//! - Error handling and logging

pub mod apt;

pub mod advisories;
pub mod apm;
pub mod artifact_usage;
pub mod audit_events;
pub mod capabilities;
pub mod capsules;
pub mod cargo;
pub mod catalog_repositories;
pub mod conan;
pub mod execution_receipts;
pub mod freezes;
pub mod galaxy;
pub mod gc;
pub mod go;
pub mod health;
pub mod helm;
pub mod hf;
pub mod iam;
pub mod iam_admin;
pub mod investigation;
pub mod knowledge;
pub(crate) mod maven;
pub mod mcp;
pub mod mcp_mirror;
pub mod mcp_tools;
pub mod metrics;
pub mod migration;
pub mod mirror_metadata;
pub mod npm;
pub mod nuget;
pub mod oci;
pub mod packages;
pub mod packslip;
pub mod passports;
pub mod playground;
pub mod policies;
pub mod policy_studio;
pub mod promotions;
pub mod publishers;
pub mod pypi;
pub mod quota;
pub mod raw;
pub(crate) mod raw_group;
pub mod reactions;
pub mod repair;
pub mod risk_assessments;
pub mod runtime_observations;
pub mod schemas;
pub mod scrub;
pub mod search;
pub mod simulation;
pub mod storage_migration;
pub mod storage_relocation;
pub mod storage_tiering;
pub mod terraform;
pub mod terraform_modules;
pub mod time_machine;
pub mod yum;

use axum::http::{HeaderMap, header};
use hodei_authz::{Credentials, VerifiedContext, verify_principal};

use crate::app_state::AppState;
use crate::audit::{AuditContext, AuditEvent, AuditResult};
use kernel::application::ports::clock::Identity;

/// The bearer token of a request.
///
/// Only `Bearer <token>` is accepted, and the token cannot be empty: a
/// header with the scheme but without a token is not a credential.
///
/// It lives here because three surfaces need it, and three copies of the
/// same rule are three rules that can stop agreeing.
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("Bearer") || token.is_empty() {
        return None;
    }
    Some(token.to_string())
}

/// Why a request could not be authenticated.
///
/// The two cases are different and the caller has to answer them
/// differently: a credential that is not valid is the caller's problem
/// (401), and a verifier that could not answer is the service's (503).
/// Answering 401 to an outage tells the caller to change a credential
/// that was fine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authentication {
    /// The credential is missing or is not valid.
    Unauthorized,
    /// The verifier could not answer.
    Unavailable,
}

/// The verified principal of a request.
///
/// Authentication is the first gate: a request without a credential does
/// not get to look at what it asks for, and so it cannot turn into a 400
/// that says something about a path the caller may not know about.
///
/// It lives here because the surfaces that read the catalog need it, and
/// copies of the same rule are rules that can stop agreeing. The raw
/// and the OCI surfaces still have their own: they answer the challenge
/// with a header of their own, and that is their business.
pub(crate) async fn the_context(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<VerifiedContext, Authentication> {
    let token = bearer_token(headers).ok_or(Authentication::Unauthorized)?;
    let principal =
        match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(token)).await {
            Ok(principal) => principal,
            Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
                return Err(Authentication::Unavailable);
            }
            Err(_) => return Err(Authentication::Unauthorized),
        };
    Ok(VerifiedContext::from_principal(principal))
}

/// Record a security event.
///
/// The event never carries a credential: it identifies who acted, in which
/// verified account, what they acted on and how it ended.
///
/// **The coverage of each operation is declared, and the two kinds are
/// never confused:**
///
/// - The operations whose mutation is a transaction -- a publication above
///   all -- carry a REQUIRED audit event written inside that very
///   transaction, by the catalog (`hodei-catalog-storage`): if the event's
///   row cannot be written, the mutation does not happen either, and the
///   operation cannot announce a persistence it did not achieve. The event
///   lands in the durable outbox and the composition's delivery worker
///   carries it; the attempt and the denial travel as their own `result`,
///   never as the effect.
/// - Every OTHER audited surface goes through this seam, and this seam is
///   **diagnostic, best-effort** (`tracing`): a sink that is unavailable is
///   reported and never turns into a decision, because losing the trail
///   must not change the answer the caller gets, and an operation that
///   already happened cannot un-happen to make room for its trail. This is
///   the declared limit (`docs/security/audit-events.md`), and the
///   composition's durable delivery machine does not change it: what it
///   carries is what the catalog wrote transactionally.
pub(crate) fn record_audit(
    state: &AppState,
    actor: &str,
    tenant: &str,
    action: &str,
    resource: &str,
    result: AuditResult,
    correlation_id: &str,
) {
    let event = AuditEvent::new(
        state.identity.new_id(),
        AuditContext::new(actor, tenant, correlation_id),
        state.identity.now(),
        action,
        resource,
        None,
        result,
    );
    if state.audit_sink.record(&event).is_err() {
        tracing::warn!(
            correlation_id = %correlation_id,
            "audit sink failed; security event was not persisted"
        );
    }
}

/// The identifier that ties the audit events of one request together.
///
/// It comes from the `x-request-id` header when the caller sends one, and it
/// is generated otherwise. A caller-supplied value is accepted only when it
/// is short and free of control characters and whitespace, because it ends up
/// in a log line.
pub(crate) fn correlation_id(headers: &HeaderMap, identity: &Identity) -> String {
    headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .chars()
                    .all(|character| !character.is_control() && !character.is_whitespace())
        })
        .map(str::to_string)
        .unwrap_or_else(|| identity.new_id())
}

/// The pairs of a query string, with the values decoded.
///
/// The values arrive percent-encoded, and one that cannot be decoded is a
/// query that does not say what it says: the caller decides what to do
/// with that, and this only tells it.
///
/// It lives here because three surfaces read a query string, and three
/// copies of the same rule are three rules that can stop agreeing.
pub(crate) fn the_query_values(raw: Option<&str>) -> Option<Vec<(String, String)>> {
    let raw = raw?;
    if raw.is_empty() {
        return Some(Vec::new());
    }
    let mut values = Vec::new();
    for pair in raw.split('&') {
        let (key, value) = pair.split_once('=')?;
        values.push((percent_decode(key)?, percent_decode(value)?));
    }
    Some(values)
}

/// The one value of a key in a query string.
///
/// A query that names the key twice does not say which of the two it
/// means, and a query that does not name it says nothing about it: both
/// are a request that is not coherent, and both are the same answer.
///
/// It lives here with the pairs because the two rules are the same rule.
pub(crate) fn the_one_value(raw: Option<&str>, key: &str) -> Option<String> {
    let values = the_query_values(raw)?;
    let mut found: Option<String> = None;
    for (name, value) in values {
        if name != key {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(value);
    }
    found
}

/// The body of an error.
///
/// The **kind** is what a client needs to tell one failure from another:
/// a permission that was refused, a thing that is not there, a thing
/// that is broken, and a decision that could not be taken are four
/// different answers, and a client that cannot tell them apart says
/// "nothing here" for all of them. A corrupt row and an authorizer that
/// could not decide are both a `500`, and the status alone cannot tell
/// them apart.
///
/// The message is for the person who reads the log. It never names a
/// resource of another account: the answer to a thing that is not there
/// is the same whether it is not there or it belongs to somebody else.
pub(crate) fn error_body(kind: &str, message: &str) -> String {
    serde_json::json!({ "error": kind, "message": message }).to_string()
}

/// The text of a percent-encoded value.
///
/// A value that is not percent-encoded is returned as it is, and one that
/// is malformed is not returned: a query that cannot be read is a query
/// that does not say what it says.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex(*bytes.get(index + 1)?)?;
                let low = hex(*bytes.get(index + 2)?)?;
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// The value of a hexadecimal digit.
fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
