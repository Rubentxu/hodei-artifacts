//! IAM administration wired into Artifacts (HSP-572, PROP-I-07).
//!
//! This is the composition-root authority the login flow was
//! waiting for: the `(issuer, subject)` link table, identities,
//! groups, memberships and assignments, administered only through
//! the existing authorization gate. The production
//! [`crate::login::NoLinkTableResolver`] remains the fallback when
//! `security.iam_admin_enabled` is not declared; when it is, this
//! module's resolver is the one handed to the login/session wiring,
//! so session validations re-resolve memberships here on every
//! request under the authoritative freshness commitment.
//!
//! The canonical, publishable implementation of this contract is
//! the `hodei-iam` crate in the `hodei-authz` repository (same
//! operations, same port shapes, same guards). It is not yet
//! published, and Artifacts consumes only published crates by
//! version pin, so until the supervisor publishes and repins it,
//! this module is the interim in-process authority — process-local
//! like the login transaction/session stores and the
//! [`crate::effective_authorization::MutationLedger`]: it does not
//! survive a restart, and real durability is pending the
//! proprietary-store (Dgraph) adapter behind the same operations.
//! That limit is declared here and at bootstrap, never simulated.
//!
//! Ownership (CTR-07): IAM writes identities, links, groups,
//! memberships and assignments (attachments naming a policy
//! document id). Policy documents and resource bindings stay with
//! policies/the authorization bundle; this module never writes
//! them. Every mutation is gate-checked (`iam` actions on the
//! target resource through the common `AuthorizationPort`), carries
//! an expected revision and an idempotency key bound to caller,
//! account and payload, and appends its audit event under the same
//! lock as the change. The first administrator comes from the
//! audited one-shot bootstrap in `crate::bootstrap` (declared in
//! configuration), never from an endpoint.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hodei_authn::{AuthnError, IdentityLinkResolver, LinkedIdentity};
use hodei_authz::hodei_hrn::Hrn;
use hodei_authz::{
    AccountId, ActionId, Attributes, AuthorizationPort, AuthorizationRequest, ExternalIdentity,
    GroupId, PrincipalId, ResourceRef, VerifiedContext,
};
use thiserror::Error;

use crate::authorization::AuthorizerPort;

/// Adapt Artifacts' synchronous authorizer port to the common async
/// `AuthorizationPort` the IAM service checks against, so embedded
/// administration asks the very same gate the admin surface asks.
pub fn authorization_port(authorizer: Arc<dyn AuthorizerPort>) -> Arc<dyn AuthorizationPort> {
    Arc::new(AuthorizerPortGate(authorizer))
}

struct AuthorizerPortGate(Arc<dyn AuthorizerPort>);

#[async_trait]
impl AuthorizationPort for AuthorizerPortGate {
    async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcomeAlias {
        self.0.authorize(request)
    }
}

type AuthorizationOutcomeAlias = hodei_authz::AuthorizationOutcome;

/// Idempotency key of a retriable administration mutation, bound by
/// the service to caller, account and payload fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(value: impl Into<String>) -> Result<Self, AdminError> {
        let value = value.into();
        if value.is_empty() || value.len() > 256 {
            return Err(AdminError::InvalidKey);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle of an IAM identity (see the `hodei-iam` crate: only
/// `Active` identities resolve through a link).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdentityStatus {
    Invited,
    Active,
    Suspended,
}

impl IdentityStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityStatus::Invited => "invited",
            IdentityStatus::Active => "active",
            IdentityStatus::Suspended => "suspended",
        }
    }

    pub fn parse(value: &str) -> Result<Self, AdminError> {
        match value {
            "invited" => Ok(IdentityStatus::Invited),
            "active" => Ok(IdentityStatus::Active),
            "suspended" => Ok(IdentityStatus::Suspended),
            other => Err(AdminError::InvalidInput(format!(
                "unknown identity status {other:?}: use invited, active or suspended"
            ))),
        }
    }
}

/// Whom an assignment attaches a policy document to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum AssignmentTarget {
    Principal(PrincipalId),
    Group(GroupId),
}

impl AssignmentTarget {
    pub fn storage_key(&self) -> String {
        match self {
            AssignmentTarget::Principal(subject) => format!("principal:{subject}"),
            AssignmentTarget::Group(group) => format!("group:{}", group.as_str()),
        }
    }

    pub fn parse(kind: &str, value: &str) -> Result<Self, AdminError> {
        match kind {
            "principal" => Ok(AssignmentTarget::Principal(
                PrincipalId::new(value.to_string())
                    .map_err(|error| AdminError::InvalidInput(error.to_string()))?,
            )),
            "group" => Ok(AssignmentTarget::Group(
                GroupId::new(value.to_string())
                    .map_err(|error| AdminError::InvalidInput(error.to_string()))?,
            )),
            other => Err(AdminError::InvalidInput(format!(
                "unknown assignment target kind {other:?}: use principal or group"
            ))),
        }
    }
}

/// Result of one applied mutation, returned again on replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMutation {
    pub key: IdempotencyKey,
    pub result_revision: u64,
    pub result: String,
}

/// How one audit event ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditOutcome {
    Applied,
    Refused,
}

impl AuditOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuditOutcome::Applied => "applied",
            AuditOutcome::Refused => "refused",
        }
    }
}

/// One audit record, appended under the same lock as its change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub sequence: u64,
    pub key: Option<IdempotencyKey>,
    pub event: String,
    pub actor: Option<PrincipalId>,
    pub account: Option<AccountId>,
    pub result_revision: u64,
    pub outcome: AuditOutcome,
}

/// Why an administration operation was refused without side effects.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AdminError {
    #[error("idempotency key is empty or too long")]
    InvalidKey,
    #[error("expected revision {expected} but IAM is at {current}")]
    RevisionConflict { expected: u64, current: u64 },
    #[error("idempotency key was already used with a different payload")]
    KeyReuseWithDifferentPayload,
    #[error("the authorization gate did not permit this administration ({action} on {resource})")]
    NotAuthorized { action: String, resource: String },
    #[error("target belongs to another account than the administrator's")]
    WrongAccount,
    #[error("invalid identity subject: {0}")]
    InvalidSubject(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("identity not found: {0}")]
    IdentityNotFound(String),
    #[error("identity already exists: {0}")]
    IdentityAlreadyExists(String),
    #[error("group not found: {0}")]
    GroupNotFound(String),
    #[error("group already exists: {0}")]
    GroupAlreadyExists(String),
    #[error("membership not found: {group} for {subject}")]
    MembershipNotFound { group: String, subject: String },
    #[error("assignment not found: policy {policy_id} for {target}")]
    AssignmentNotFound { policy_id: String, target: String },
    #[error("invalid identity state: {0}")]
    InvalidState(String),
    #[error("the bootstrap administrator already exists")]
    AlreadyBootstrapped,
}

struct IdentityRecord {
    account: AccountId,
    status: IdentityStatus,
    attributes: Attributes,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct AssignmentRecord {
    account: AccountId,
    target: AssignmentTarget,
    policy_id: String,
}

#[derive(Default)]
struct IamData {
    identities: BTreeMap<PrincipalId, IdentityRecord>,
    links: BTreeMap<(String, PrincipalId), PrincipalId>,
    groups: BTreeSet<(AccountId, GroupId)>,
    memberships: BTreeSet<(AccountId, GroupId, PrincipalId)>,
    assignments: BTreeSet<AssignmentRecord>,
    bootstrapped: bool,
}

#[derive(Default)]
struct AuthorityState {
    data: IamData,
    revision: u64,
    entries: HashMap<String, (String, StoredMutation)>,
    audit: Vec<AuditEvent>,
}

/// Process-local IAM authority: one writer, in-memory only (see the
/// module docs for the durability declaration).
pub struct IamAuthority {
    state: Mutex<AuthorityState>,
}

impl Default for IamAuthority {
    fn default() -> Self {
        Self::new()
    }
}

impl IamAuthority {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AuthorityState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AuthorityState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push_audit(
        state: &mut AuthorityState,
        key: Option<IdempotencyKey>,
        event: &str,
        actor: Option<PrincipalId>,
        account: Option<AccountId>,
        outcome: AuditOutcome,
    ) {
        let sequence = state.audit.len() as u64;
        let result_revision = state.revision;
        state.audit.push(AuditEvent {
            sequence,
            key,
            event: event.to_string(),
            actor,
            account,
            result_revision,
            outcome,
        });
    }

    fn idempotent_result(
        &self,
        key: &IdempotencyKey,
        payload_fingerprint: &str,
    ) -> Result<Option<StoredMutation>, AdminError> {
        let state = self.lock();
        match state.entries.get(key.as_str()) {
            None => Ok(None),
            Some((fingerprint, stored)) if fingerprint == payload_fingerprint => {
                Ok(Some(stored.clone()))
            }
            Some(_) => Err(AdminError::KeyReuseWithDifferentPayload),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &self,
        key: IdempotencyKey,
        payload_fingerprint: &str,
        expected_revision: u64,
        audit_event: &str,
        actor: PrincipalId,
        account: AccountId,
        mutate: impl FnOnce(&mut IamData) -> Result<String, AdminError>,
    ) -> Result<StoredMutation, AdminError> {
        let mut state = self.lock();
        if let Some((fingerprint, stored)) = state.entries.get(key.as_str()) {
            if fingerprint == payload_fingerprint {
                return Ok(stored.clone());
            }
            return Err(AdminError::KeyReuseWithDifferentPayload);
        }
        if expected_revision != state.revision {
            return Err(AdminError::RevisionConflict {
                expected: expected_revision,
                current: state.revision,
            });
        }
        let result = mutate(&mut state.data)?;
        state.revision += 1;
        let stored = StoredMutation {
            key: key.clone(),
            result_revision: state.revision,
            result,
        };
        state.entries.insert(
            key.as_str().to_string(),
            (payload_fingerprint.to_string(), stored.clone()),
        );
        Self::push_audit(
            &mut state,
            Some(key),
            audit_event,
            Some(actor),
            Some(account),
            AuditOutcome::Applied,
        );
        Ok(stored)
    }

    fn record_refused(&self, event: &str, actor: PrincipalId, account: AccountId) {
        let mut state = self.lock();
        Self::push_audit(
            &mut state,
            None,
            event,
            Some(actor),
            Some(account),
            AuditOutcome::Refused,
        );
    }

    fn resolve(&self, external: &ExternalIdentity) -> Option<LinkedIdentity> {
        let state = self.lock();
        let subject = state
            .data
            .links
            .get(&(external.issuer().to_string(), external.subject().clone()))?;
        let record = state.data.identities.get(subject)?;
        if record.status != IdentityStatus::Active {
            return None;
        }
        let groups = state
            .data
            .memberships
            .iter()
            .filter(|(member_account, _, member_subject)| {
                member_account == &record.account && member_subject == subject
            })
            .map(|(_, group, _)| group.clone())
            .collect();
        Some(LinkedIdentity {
            subject: subject.clone(),
            account: record.account.clone(),
            groups,
            attributes: record.attributes.clone(),
        })
    }
}

/// Gate-checked IAM administration over an [`IamAuthority`]. Every
/// mutation: idempotent replay first, account scope, gate permit,
/// then the store applies at the expected revision with its audit
/// event — the same order as the `hodei-iam` crate.
pub struct IamAdminService {
    authority: Arc<IamAuthority>,
    gate: Arc<dyn AuthorizationPort>,
}

impl IamAdminService {
    pub fn new(authority: Arc<IamAuthority>, gate: Arc<dyn AuthorizationPort>) -> Self {
        Self { authority, gate }
    }

    pub fn current_revision(&self) -> u64 {
        self.authority.lock().revision
    }

    pub fn audit_trail(&self) -> Vec<AuditEvent> {
        self.authority.lock().audit.clone()
    }

    pub fn groups_of(&self, subject: &PrincipalId) -> BTreeSet<GroupId> {
        let state = self.authority.lock();
        let Some(record) = state.data.identities.get(subject) else {
            return BTreeSet::new();
        };
        state
            .data
            .memberships
            .iter()
            .filter(|(member_account, _, member_subject)| {
                member_account == &record.account && member_subject == subject
            })
            .map(|(_, group, _)| group.clone())
            .collect()
    }

    /// Assignments (policy attachments) recorded for a target.
    pub fn assignments_for(&self, target: &AssignmentTarget) -> Vec<(AccountId, String)> {
        let state = self.authority.lock();
        state
            .data
            .assignments
            .iter()
            .filter(|record| &record.target == target)
            .map(|record| (record.account.clone(), record.policy_id.clone()))
            .collect()
    }

    pub fn resolve_external(&self, external: &ExternalIdentity) -> Option<LinkedIdentity> {
        self.authority.resolve(external)
    }

    /// The login link resolver over this authority: the same
    /// instance the session layer re-resolves on every validation.
    pub fn link_resolver(&self) -> IamLinkResolver {
        IamLinkResolver {
            authority: self.authority.clone(),
        }
    }

    async fn authorize(
        &self,
        context: &VerifiedContext,
        action: &str,
        resource: &ResourceRef,
    ) -> Result<(), AdminError> {
        let action_id = ActionId::new("iam", action)
            .map_err(|error| AdminError::InvalidInput(error.to_string()))?;
        let request = AuthorizationRequest::new(context.clone(), action_id, resource.clone());
        if self.gate.decide(&request).await.allows_access() {
            Ok(())
        } else {
            self.authority.record_refused(
                &format!("Iam.{action}"),
                context.principal().subject().clone(),
                context.account().clone(),
            );
            Err(AdminError::NotAuthorized {
                action: format!("iam/{action}"),
                resource: resource.hrn().to_string(),
            })
        }
    }

    fn replay(
        &self,
        key: &IdempotencyKey,
        fingerprint: &str,
    ) -> Result<Option<StoredMutation>, AdminError> {
        self.authority.idempotent_result(key, fingerprint)
    }

    /// Explicit, auditable one-shot bootstrap of the first
    /// administrator (composition/allocation only, never an
    /// endpoint). A replay of the same bootstrap returns the stored
    /// result; a second different bootstrap is refused.
    pub fn bootstrap_admin(
        &self,
        account: AccountId,
        subject: PrincipalId,
        issuer: impl Into<String>,
        external_subject: PrincipalId,
        admin_group: GroupId,
    ) -> Result<StoredMutation, AdminError> {
        let issuer = issuer.into();
        ExternalIdentity::new(issuer.clone(), external_subject.clone())
            .map_err(|error| AdminError::InvalidInput(error.to_string()))?;
        validate_subject_account(&subject, &account)?;
        let key = IdempotencyKey::new(format!(
            "bootstrap:{}:{}:{issuer}",
            account.as_str(),
            subject.as_str()
        ))?;
        let fingerprint = format!(
            "bootstrap|{}|{}|{issuer}|{}|{}",
            account.as_str(),
            subject.as_str(),
            external_subject.as_str(),
            admin_group.as_str()
        );
        let link = (issuer, external_subject);
        let expected = self.current_revision();
        self.authority.apply(
            key,
            &fingerprint,
            expected,
            "BootstrapAdmin",
            subject.clone(),
            account.clone(),
            move |data: &mut IamData| {
                if data.bootstrapped {
                    return Err(AdminError::AlreadyBootstrapped);
                }
                if data.identities.contains_key(&subject) {
                    return Err(AdminError::IdentityAlreadyExists(subject.to_string()));
                }
                if data.links.contains_key(&link) {
                    return Err(AdminError::InvalidState(
                        "external identity is already linked".to_string(),
                    ));
                }
                data.identities.insert(
                    subject.clone(),
                    IdentityRecord {
                        account: account.clone(),
                        status: IdentityStatus::Active,
                        attributes: Attributes::new(),
                    },
                );
                data.links.insert(link, subject.clone());
                data.groups.insert((account.clone(), admin_group.clone()));
                data.memberships
                    .insert((account, admin_group, subject.clone()));
                data.bootstrapped = true;
                Ok(subject.to_string())
            },
        )
    }
    /// Create an identity in the administrator's account, either
    /// invited (resolves to nothing until linked) or active.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_identity(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        subject: PrincipalId,
        initial: IdentityStatus,
        attributes: Attributes,
    ) -> Result<StoredMutation, AdminError> {
        let fingerprint = format!(
            "create_identity|{}|{}|{}|{initial:?}|{attributes:?}",
            context.principal().subject().as_str(),
            context.account().as_str(),
            subject.as_str()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        validate_subject_account(&subject, context.account())?;
        if initial == IdentityStatus::Suspended {
            return Err(AdminError::InvalidState(
                "an identity cannot be created suspended".to_string(),
            ));
        }
        let resource = iam_resource(context.account(), "User", subject_path(&subject))?;
        self.authorize(context, "CreateIdentity", &resource).await?;
        let account = context.account().clone();
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            "Iam.CreateIdentity",
            context.principal().subject().clone(),
            account.clone(),
            move |data: &mut IamData| {
                if data.identities.contains_key(&subject) {
                    return Err(AdminError::IdentityAlreadyExists(subject.to_string()));
                }
                data.identities.insert(
                    subject.clone(),
                    IdentityRecord {
                        account,
                        status: initial,
                        attributes,
                    },
                );
                Ok(subject.to_string())
            },
        )
    }

    /// Link a verified `(issuer, subject)` pair to an identity.
    /// Linking an invited identity activates it; linking is the
    /// only way an external identity gains an internal principal —
    /// never by email or any other claim.
    pub async fn link_identity(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        issuer: impl Into<String>,
        external_subject: PrincipalId,
        subject: PrincipalId,
    ) -> Result<StoredMutation, AdminError> {
        let issuer = issuer.into();
        let fingerprint = format!(
            "link_identity|{}|{}|{issuer}|{}|{}",
            context.principal().subject().as_str(),
            context.account().as_str(),
            external_subject.as_str(),
            subject.as_str()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        ExternalIdentity::new(issuer.clone(), external_subject.clone())
            .map_err(|error| AdminError::InvalidInput(error.to_string()))?;
        validate_subject_account(&subject, context.account())?;
        let resource = iam_resource(context.account(), "User", subject_path(&subject))?;
        self.authorize(context, "LinkIdentity", &resource).await?;
        let link = (issuer.clone(), external_subject);
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            "Iam.LinkIdentity",
            context.principal().subject().clone(),
            context.account().clone(),
            move |data: &mut IamData| {
                let record = data
                    .identities
                    .get_mut(&subject)
                    .ok_or_else(|| AdminError::IdentityNotFound(subject.to_string()))?;
                if record.status == IdentityStatus::Suspended {
                    return Err(AdminError::InvalidState(
                        "cannot link a suspended identity".to_string(),
                    ));
                }
                if data.links.contains_key(&link) {
                    return Err(AdminError::InvalidState(
                        "external identity is already linked".to_string(),
                    ));
                }
                record.status = IdentityStatus::Active;
                data.links.insert(link, subject.clone());
                Ok(subject.to_string())
            },
        )
    }

    /// Suspend an identity: it stops resolving immediately in
    /// contexts resolved through IAM (login/session resolution and
    /// test resolvers), so its next gate decision and session
    /// validation there see no linked principal. The production
    /// JWT bearer principal reads no groups or links, so suspension
    /// changes no bearer decision until reissue or IAM resolution
    /// (fail-closed).
    pub async fn suspend_identity(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        subject: PrincipalId,
    ) -> Result<StoredMutation, AdminError> {
        self.set_identity_status(
            context,
            key,
            expected_revision,
            subject,
            IdentityStatus::Suspended,
            "suspend_identity",
            "SuspendIdentity",
            "Iam.SuspendIdentity",
        )
        .await
    }

    /// Reinstate a suspended identity to active.
    pub async fn reinstate_identity(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        subject: PrincipalId,
    ) -> Result<StoredMutation, AdminError> {
        self.set_identity_status(
            context,
            key,
            expected_revision,
            subject,
            IdentityStatus::Active,
            "reinstate_identity",
            "ReinstateIdentity",
            "Iam.ReinstateIdentity",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_identity_status(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        subject: PrincipalId,
        next: IdentityStatus,
        operation: &str,
        action: &str,
        audit_event: &str,
    ) -> Result<StoredMutation, AdminError> {
        let fingerprint = format!(
            "{operation}|{}|{}|{}",
            context.principal().subject().as_str(),
            context.account().as_str(),
            subject.as_str()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        validate_subject_account(&subject, context.account())?;
        let resource = iam_resource(context.account(), "User", subject_path(&subject))?;
        self.authorize(context, action, &resource).await?;
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            audit_event,
            context.principal().subject().clone(),
            context.account().clone(),
            move |data: &mut IamData| {
                let record = data
                    .identities
                    .get_mut(&subject)
                    .ok_or_else(|| AdminError::IdentityNotFound(subject.to_string()))?;
                if record.status == next {
                    return Err(AdminError::InvalidState(format!(
                        "identity is already {next:?}"
                    )));
                }
                if next == IdentityStatus::Active && record.status != IdentityStatus::Suspended {
                    return Err(AdminError::InvalidState(
                        "only a suspended identity can be reinstated".to_string(),
                    ));
                }
                record.status = next;
                Ok(subject.to_string())
            },
        )
    }

    /// Create a group in the administrator's account.
    pub async fn create_group(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        group: GroupId,
    ) -> Result<StoredMutation, AdminError> {
        let fingerprint = format!(
            "create_group|{}|{}|{}",
            context.principal().subject().as_str(),
            context.account().as_str(),
            group.as_str()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        let resource = iam_resource(context.account(), "Group", group.as_str())?;
        self.authorize(context, "CreateGroup", &resource).await?;
        let account = context.account().clone();
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            "Iam.CreateGroup",
            context.principal().subject().clone(),
            account.clone(),
            move |data: &mut IamData| {
                if !data.groups.insert((account, group.clone())) {
                    return Err(AdminError::GroupAlreadyExists(group.as_str().to_string()));
                }
                Ok(group.as_str().to_string())
            },
        )
    }

    /// Add a membership. This is the change that alters real
    /// decisions: the resolver starts reporting the group, so the
    /// principal the gate evaluates carries it as a Cedar parent.
    pub async fn add_membership(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        group: GroupId,
        subject: PrincipalId,
    ) -> Result<StoredMutation, AdminError> {
        self.membership(context, key, expected_revision, group, subject, true)
            .await
    }

    /// Remove a membership, withdrawing the group from subsequent
    /// IAM-resolved contexts (login/session resolution and test
    /// resolvers). The production JWT bearer principal carries no
    /// IAM groups, so removal changes no bearer decision until
    /// reissue or IAM resolution (fail-closed).
    pub async fn remove_membership(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        group: GroupId,
        subject: PrincipalId,
    ) -> Result<StoredMutation, AdminError> {
        self.membership(context, key, expected_revision, group, subject, false)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn membership(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        group: GroupId,
        subject: PrincipalId,
        add: bool,
    ) -> Result<StoredMutation, AdminError> {
        let operation = if add {
            "add_membership"
        } else {
            "remove_membership"
        };
        let audit_event = if add {
            "Iam.AddMembership"
        } else {
            "Iam.RemoveMembership"
        };
        let fingerprint = format!(
            "{operation}|{}|{}|{}|{}",
            context.principal().subject().as_str(),
            context.account().as_str(),
            group.as_str(),
            subject.as_str()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        validate_subject_account(&subject, context.account())?;
        let resource = iam_resource(context.account(), "Group", group.as_str())?;
        self.authorize(context, "ManageMembership", &resource)
            .await?;
        let account = context.account().clone();
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            audit_event,
            context.principal().subject().clone(),
            account.clone(),
            move |data: &mut IamData| {
                if !data.groups.contains(&(account.clone(), group.clone())) {
                    return Err(AdminError::GroupNotFound(group.as_str().to_string()));
                }
                if !data.identities.contains_key(&subject) {
                    return Err(AdminError::IdentityNotFound(subject.to_string()));
                }
                let membership = (account, group.clone(), subject.clone());
                if add {
                    if !data.memberships.insert(membership) {
                        return Err(AdminError::InvalidState(format!(
                            "{} is already a member of {}",
                            subject.as_str(),
                            group.as_str()
                        )));
                    }
                } else if !data.memberships.remove(&membership) {
                    return Err(AdminError::MembershipNotFound {
                        group: group.as_str().to_string(),
                        subject: subject.to_string(),
                    });
                }
                Ok(format!("{}|{}", group.as_str(), subject.as_str()))
            },
        )
    }

    /// Attach a policy document (owned by `hodei-policies`) to a
    /// principal or a group. IAM writes only the attachment; the
    /// document and its resource bindings are never copied here, so
    /// an assignment naming an unpublished document grants nothing.
    pub async fn assign_policy(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        target: AssignmentTarget,
        policy_id: impl Into<String>,
    ) -> Result<StoredMutation, AdminError> {
        self.assignment(
            context,
            key,
            expected_revision,
            target,
            policy_id.into(),
            true,
        )
        .await
    }

    /// Detach a policy document from a principal or a group.
    pub async fn unassign_policy(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        target: AssignmentTarget,
        policy_id: impl Into<String>,
    ) -> Result<StoredMutation, AdminError> {
        self.assignment(
            context,
            key,
            expected_revision,
            target,
            policy_id.into(),
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn assignment(
        &self,
        context: &VerifiedContext,
        key: IdempotencyKey,
        expected_revision: u64,
        target: AssignmentTarget,
        policy_id: String,
        attach: bool,
    ) -> Result<StoredMutation, AdminError> {
        if policy_id.is_empty() || policy_id.len() > 128 {
            return Err(AdminError::InvalidInput(
                "policy_id must be non-empty and at most 128 bytes".to_string(),
            ));
        }
        let operation = if attach {
            "assign_policy"
        } else {
            "unassign_policy"
        };
        let action = if attach {
            "AssignPolicy"
        } else {
            "UnassignPolicy"
        };
        let audit_event = if attach {
            "Iam.AssignPolicy"
        } else {
            "Iam.UnassignPolicy"
        };
        let account = context.account().clone();
        if let AssignmentTarget::Principal(subject) = &target {
            validate_subject_account(subject, &account)?;
        }
        let fingerprint = format!(
            "{operation}|{}|{}|{}|{policy_id}",
            context.principal().subject().as_str(),
            account.as_str(),
            target.storage_key()
        );
        if let Some(stored) = self.replay(&key, &fingerprint)? {
            return Ok(stored);
        }
        let resource = iam_resource(&account, "Policy", &policy_id)?;
        self.authorize(context, action, &resource).await?;
        self.authority.apply(
            key,
            &fingerprint,
            expected_revision,
            audit_event,
            context.principal().subject().clone(),
            account.clone(),
            move |data: &mut IamData| {
                match &target {
                    AssignmentTarget::Principal(subject) => {
                        if !data.identities.contains_key(subject) {
                            return Err(AdminError::IdentityNotFound(subject.to_string()));
                        }
                    }
                    AssignmentTarget::Group(group) => {
                        if !data.groups.contains(&(account.clone(), group.clone())) {
                            return Err(AdminError::GroupNotFound(group.as_str().to_string()));
                        }
                    }
                }
                let record = AssignmentRecord {
                    account,
                    target: target.clone(),
                    policy_id: policy_id.clone(),
                };
                if attach {
                    if !data.assignments.insert(record) {
                        return Err(AdminError::InvalidState(format!(
                            "policy {policy_id} is already assigned to {}",
                            target.storage_key()
                        )));
                    }
                } else if !data.assignments.remove(&record) {
                    return Err(AdminError::AssignmentNotFound {
                        policy_id,
                        target: target.storage_key(),
                    });
                }
                Ok(format!("{}|{policy_id}", target.storage_key()))
            },
        )
    }
}

/// `hodei-authn`'s link-resolution port over an [`IamAuthority`].
pub struct IamLinkResolver {
    authority: Arc<IamAuthority>,
}

#[async_trait]
impl IdentityLinkResolver for IamLinkResolver {
    async fn resolve(
        &self,
        external: &ExternalIdentity,
    ) -> Result<Option<LinkedIdentity>, AuthnError> {
        Ok(self.authority.resolve(external))
    }
}

fn validate_subject_account(subject: &PrincipalId, account: &AccountId) -> Result<(), AdminError> {
    let hrn: Hrn = subject
        .as_str()
        .parse()
        .map_err(|error| AdminError::InvalidSubject(format!("{error}")))?;
    if hrn.service() != "iam" || !matches!(hrn.resource_type(), "User" | "ServiceAccount") {
        return Err(AdminError::InvalidSubject(
            "subject must be an IAM User or ServiceAccount HRN".to_string(),
        ));
    }
    if hrn.account() != account.as_str() {
        return Err(AdminError::WrongAccount);
    }
    Ok(())
}

fn subject_path(subject: &PrincipalId) -> &str {
    subject
        .as_str()
        .rsplit(':')
        .next()
        .unwrap_or(subject.as_str())
        .rsplit('/')
        .next()
        .unwrap_or(subject.as_str())
}

fn iam_resource(
    account: &AccountId,
    resource_type: &str,
    resource_id: &str,
) -> Result<ResourceRef, AdminError> {
    let hrn = Hrn::new(
        "hodei",
        "iam",
        "",
        account.as_str(),
        resource_type,
        resource_id,
    )
    .map_err(|error| AdminError::InvalidInput(error.to_string()))?;
    ResourceRef::new(hrn).map_err(|error| AdminError::InvalidInput(error.to_string()))
}
