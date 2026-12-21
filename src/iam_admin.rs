//! IAM administration wired into Artifacts (HSP-572, PROP-I-07).
//!
//! The authority is the published `hodei-iam` 0.1.0 crate from the
//! `hodei-authz` repository (registry pin `=0.1.0`, dependency key
//! `hodei-iam-admin` because the in-repo legacy crate
//! `crates/hodei-iam` owns the plain key in this package; see the
//! note in `Cargo.toml`): identities, `(issuer, subject)` links,
//! groups, memberships and assignments, every mutation checked
//! against the common authorization gate before it applies, with
//! expected revision, caller/account/payload-bound idempotency and
//! its audit event under the same lock. This module is only the
//! composition glue Artifacts adds around it: re-exports so the
//! wiring (`bootstrap`, handlers, capabilities, login) names one
//! local path, and the adapter from Artifacts' synchronous
//! [`AuthorizerPort`] to the common async `AuthorizationPort` the
//! crate service checks against. No model, store or service logic
//! is duplicated here.
//!
//! The shipped store is the crate's process-local
//! [`InMemoryIamStore`](hodei_iam_admin::InMemoryIamStore): like the
//! login transaction/session stores and the
//! [`crate::effective_authorization::MutationLedger`] it does not
//! survive a restart, and real durability is pending the
//! proprietary-store (Dgraph) adapter behind the same `IamStore`
//! port. That limit is declared here and at bootstrap, never
//! simulated.
//!
//! Ownership (CTR-07): IAM writes identities, links, groups,
//! memberships and assignments (attachments naming a policy
//! document id). Policy documents and resource bindings stay with
//! policies/the authorization bundle; neither the crate nor this
//! wiring writes them. The first administrator comes from the
//! audited one-shot bootstrap in `crate::bootstrap` (declared in
//! configuration), never from an endpoint. When
//! `security.iam_admin_enabled` is not declared, the production
//! [`crate::login::NoLinkTableResolver`] remains the fallback; when
//! it is, the crate service's link resolver is handed to the
//! login/session wiring, so session validations re-resolve
//! memberships on every request under the authoritative freshness
//! commitment. The same resolver instance is also composed into the
//! production bearer JWT authenticator (HSP-578,
//! `crate::bootstrap::wire_bearer_iam_authority`), so bearer
//! authentications re-resolve link, suspension and memberships on
//! every request under that same commitment; without IAM
//! administration the bearer authenticator keeps its declared
//! no-groups posture.

use std::sync::Arc;

use async_trait::async_trait;
use hodei_authz::{AuthorizationPort, AuthorizationRequest};

use crate::authorization::AuthorizerPort;

/// The IAM administration contract of the published crate, under
/// the local path the Artifacts wiring already names.
pub use hodei_iam_admin::{
    AdminError, AssignmentTarget, AuditEvent, AuditOutcome, IamAdminService, IamStore,
    IdempotencyKey, IdentityStatus, InMemoryIamStore, RoleTrust, StoredMutation,
};

/// Adapt Artifacts' synchronous authorizer port to the common async
/// `AuthorizationPort` the IAM service checks against, so embedded
/// administration asks the very same gate the admin surface asks.
pub fn authorization_port(authorizer: Arc<dyn AuthorizerPort>) -> Arc<dyn AuthorizationPort> {
    Arc::new(AuthorizerPortGate(authorizer))
}

struct AuthorizerPortGate(Arc<dyn AuthorizerPort>);

#[async_trait]
impl AuthorizationPort for AuthorizerPortGate {
    async fn decide(&self, request: &AuthorizationRequest) -> hodei_authz::AuthorizationOutcome {
        self.0.authorize(request)
    }
}
