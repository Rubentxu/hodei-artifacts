//! Publisher → role adapter (HSP-574, PROP-I-09; CTR-04/13/14).
//!
//! Location: this module lives in Artifacts, next to the exchange it
//! adapts, because the binding (`TrustedPublisher`) and the mint are
//! Artifacts-owned; the role model itself stays in the published
//! `hodei-iam` (trust, assignment, assumption, boundaries) and
//! `hodei-authz` (boundary intersection). No new capability in the
//! libraries was needed, so no new publication is required here.
//!
//! What the adapter adds over the legacy exchange, in order, each
//! check separately observable before anything is issued:
//!
//! 1. **Receiver trust, binding half.** The OIDC token is verified by
//!    exactly the shared `verify_token` path: JWKS signature, exact
//!    `iss`/`aud`/`sub`/pinned claims against the registry record the
//!    caller named, freshness and single-use `jti`. The record's
//!    account, repository, pinned `resource_hrn`, issuer and audience
//!    are the receiver facts; the token chooses none of them.
//! 2. **Receiver trust, IAM half.** The role definition must exist
//!    and be active, must trust the workload's IAM service principal
//!    directly (an authorized assignment) or through a current group,
//!    and must trust the binding's issuer as origin. `assume_role`
//!    re-checks all of it under the store lock; this pre-check only
//!    makes the refusal reason distinct.
//! 3. **Boundary.** The requested boundary is `{UploadAsset} ×
//!    {binding.resource_hrn}`; the effective boundary is the role
//!    ceiling intersected with it (only ever narrower). Issuance
//!    requires the effective boundary to allow the upload on that
//!    exact resource.
//! 4. **Assumer authorization.** `iam/AssumeRole` at the IAM gate on
//!    the workload's verified context (built here from the verified
//!    token facts, never from client input), on top of the trust
//!    checks inside `assume_role`.
//!
//! Assignment is a separate, earlier, gated act (`iam/AssignRole` /
//! `iam/DefineRole` in `hodei-iam`): assigning a role to the workload
//! service principal changes only the trust set — it creates no
//! session and delivers nothing to the administrator who assigned
//! it. Delivery happens only here, to the workload itself, when its
//! own CI token proves the binding. The administrator's context
//! cannot assume on the workload's behalf: assumption names the
//! caller's own subject, which the trust set does not admit.
//!
//! **Opaque-id reserve (binding condition).** `hodei-iam` 0.2.0 mints
//! sequential role-session ids (`rs-{seq}`) and its
//! `RoleSessionAuthenticator` treats the presented id as a bearer
//! token. This adapter therefore does **not** wire that authenticator
//! as a credential edge anywhere in Artifacts: the only bearer a
//! workload presents is the signed publisher credential, which
//! carries the session id inside its signed claims. Before any
//! future wiring that accepts a bare role-session id, `hodei-iam`
//! must mint opaque random ids and publish a new version (supervisor
//! publication order: fix in `hodei-authz` repo → publish → repin
//! here; no permanent `[patch]`).

use hodei_authz::{
    AccountId, AuthorityBoundary, Credentials, ExternalIdentity, PrincipalAuthenticator,
    PrincipalClaims, PrincipalId, RoleId, verify_principal,
};
use hodei_iam_admin::{AdminError, IdempotencyKey};
use sha2::{Digest, Sha256};

use super::credential::{PublisherClaims, UPLOAD_ACTION, iam_service_principal, new_jti};
use super::{Exchange, ExchangeError, PublishersService, unix_now};
use crate::actions;
use crate::iam_admin::IamAdminService;

/// Authenticator that vouches only for facts this adapter already
/// verified through the JWKS path (the same pattern as the publisher
/// `CredentialAuthenticator`): it returns pre-verified claims so
/// `verify_principal` can build the workload context `assume_role`
/// requires. It never looks at a client-presented token.
struct VerifiedWorkloadClaims(PrincipalClaims);

#[async_trait::async_trait]
impl PrincipalAuthenticator for VerifiedWorkloadClaims {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, hodei_authz::AuthenticationError> {
        Ok(self.0.clone())
    }
}

impl PublishersService {
    /// Exchange a CI OIDC token for a role-bound publisher credential
    /// (HSP-574): the legacy binding verification, then IAM receiver
    /// trust, boundary and assumption, and only then a mint. On any
    /// refusal nothing is issued and (past the binding check) no role
    /// session is created; the client-visible answer stays the generic
    /// exchange denial, the distinct reason is for the service trail.
    pub async fn exchange_with_role(
        &self,
        token: &str,
        account: &str,
        repository: &str,
        role: &str,
        iam: &IamAdminService,
    ) -> Result<Exchange, ExchangeError> {
        // 1. Receiver trust, binding half (shared with the legacy path).
        let verified = self.verify_token(token, account, repository).await?;
        let record = &verified.record;
        let workload_sa = iam_service_principal(&record.account, &verified.subject);

        let account_id = AccountId::new(record.account.clone())
            .map_err(|_| ExchangeError::Denied("role_account"))?;
        let role_id =
            RoleId::new(role.to_string()).map_err(|_| ExchangeError::Denied("role_invalid"))?;
        let service_principal = PrincipalId::new(workload_sa.clone())
            .map_err(|_| ExchangeError::Denied("role_principal"))?;

        // The binding must pin the exact repository resource the role
        // boundary will scope to; an unpinned binding cannot enter the
        // role model (the legacy exchange still accepts it).
        let resource: hodei_authz::hodei_hrn::Hrn = record
            .resource_hrn
            .parse()
            .map_err(|_| ExchangeError::Denied("binding_resource_unpinned"))?;
        // Defense in depth (HSP-574 review, F2): the pin must name
        // this binding's account and repository, as the registration
        // handler requires; a record written by any other path is
        // refused here, without issuing.
        if resource.account() != record.account
            || resource.resource_type() != "repository"
            || resource.resource_path() != record.repository
        {
            return Err(ExchangeError::Denied("binding_resource_unpinned"));
        }

        // 2. Receiver trust, IAM half — checked explicitly, then again
        // inside `assume_role` under the lock.
        let definition = iam
            .role_definition(&account_id, &role_id)
            .ok_or(ExchangeError::Denied("role_not_found"))?;
        if !definition.active {
            return Err(ExchangeError::Denied("role_inactive"));
        }
        let principal_trusted = definition.trust.principals.contains(&service_principal);
        let group_trusted = iam
            .groups_of(&service_principal)
            .iter()
            .any(|group| definition.trust.groups.contains(group));
        if !principal_trusted && !group_trusted {
            return Err(ExchangeError::Denied("receiver_not_trusted"));
        }
        if !definition.trust.origins.contains(&record.issuer) {
            return Err(ExchangeError::Denied("receiver_origin_not_trusted"));
        }

        // 3. Boundary: ceiling ∩ {UploadAsset × pinned resource} must
        // still allow the upload this credential will perform.
        let upload = actions::upload_asset();
        let requested = AuthorityBoundary::new([upload.clone()], [record.resource_hrn.clone()])
            .map_err(|_| ExchangeError::Denied("binding_resource_unpinned"))?;
        let effective = definition.ceiling.intersect(&requested);
        if !effective.allows(&upload, &resource) {
            return Err(ExchangeError::Denied("outside_role_boundary"));
        }

        // 4. Assumption by the workload itself: gate authorization
        // (`iam/AssumeRole`) plus the trust re-check inside IAM.
        let duration_secs = self
            .settings
            .credential_ttl
            .as_secs()
            .min(definition.max_duration_secs.max(0) as u64);
        if duration_secs == 0 {
            return Err(ExchangeError::Denied("role_duration_out_of_range"));
        }
        let external = ExternalIdentity::new(record.issuer.clone(), service_principal.clone())
            .map_err(|_| ExchangeError::Denied("receiver_origin_invalid"))?;
        let claims = PrincipalClaims::new(service_principal.clone(), account_id.clone())
            .with_external_identity(external);
        let context = verify_principal(
            &VerifiedWorkloadClaims(claims),
            &Credentials::bearer("publisher-role-adapter"),
        )
        .await
        .map_err(|_| ExchangeError::Denied("workload_context_invalid"))?;
        let context = hodei_authz::VerifiedContext::from_principal(context);

        let fingerprint_short: String = Sha256::digest(record.fingerprint().as_bytes())
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        let key = IdempotencyKey::new(format!(
            "publisher-role:{}:{}:{}",
            record.id,
            fingerprint_short,
            new_jti()
        ))
        .map_err(|_| ExchangeError::Denied("role_key_invalid"))?;
        let now = unix_now() as i64;
        let assumed = {
            let mut attempt = iam
                .assume_role(
                    &context,
                    key.clone(),
                    iam.current_revision(),
                    role_id.clone(),
                    requested.clone(),
                    duration_secs as i64,
                    now,
                    None,
                )
                .await;
            let mut retries = 0;
            while matches!(attempt, Err(AdminError::RevisionConflict { .. })) && retries < 3 {
                retries += 1;
                attempt = iam
                    .assume_role(
                        &context,
                        key.clone(),
                        iam.current_revision(),
                        role_id.clone(),
                        requested.clone(),
                        duration_secs as i64,
                        now,
                        None,
                    )
                    .await;
            }
            attempt.map_err(|error| match error {
                AdminError::NotAuthorized { .. } => ExchangeError::Denied("assume_not_authorized"),
                AdminError::RoleUntrustedPrincipal(_) | AdminError::RoleUntrustedOrigin(_) => {
                    ExchangeError::Denied("receiver_not_trusted")
                }
                AdminError::OriginDeactivated(_) => ExchangeError::Denied("origin_deactivated"),
                AdminError::RoleInactive(_) => ExchangeError::Denied("role_inactive"),
                AdminError::RoleNotFound(_) => ExchangeError::Denied("role_not_found"),
                AdminError::IdentityNotFound(_) => {
                    ExchangeError::Denied("workload_identity_missing")
                }
                _ => ExchangeError::Denied("role_assumption_refused"),
            })?
        };

        // 5. Mint: the signed publisher credential, now bound to the
        // role session. Its subject is the IAM service principal the
        // session acts as, so the publish gate can bind claims ↔
        // session exactly.
        let session_id = assumed.session.id().as_str().to_string();
        let ttl = duration_secs;
        let claims = PublisherClaims {
            iss: super::credential::CREDENTIAL_ISSUER.to_string(),
            aud: super::credential::CREDENTIAL_AUDIENCE.to_string(),
            sub: workload_sa.clone(),
            account: record.account.clone(),
            repo: record.repository.clone(),
            acts: vec![UPLOAD_ACTION.to_string()],
            publisher: record.id.clone(),
            fp: record.fingerprint(),
            role: Some(role_id.as_str().to_string()),
            rsession: Some(session_id.clone()),
            iat: now,
            exp: now + ttl as i64,
            jti: new_jti(),
        };
        let credential = self
            .signer
            .mint(&claims)
            .map_err(|_| ExchangeError::Unavailable("credential_signing"))?;
        Ok(Exchange {
            credential,
            workload: workload_sa,
            account: record.account.clone(),
            repository: record.repository.clone(),
            expires_in: ttl,
            role: Some(role_id.as_str().to_string()),
            role_session: Some(session_id),
        })
    }
}
