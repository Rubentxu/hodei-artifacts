//! The adapter that asks for a reevaluation.
//!
//! The runtime knows that a decision has to change. It does not know how
//! a decision is taken, what a policy is, or what a promotion is. This
//! adapter is the bridge: it builds the request, it asks the promotion
//! service, and it links the new decision to the one it replaces.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_catalog::TrustLedger;
use hodei_reactive::reactions::{DecisionRequester, Reevaluation};
use hodei_trust_policy::context::TrustContext;
use hodei_trust_policy::gate::AuthorizationResult;
use hodei_trust_policy::ports::DecisionStore;
use hodei_trust_policy::promotion::{DecisionId, PromotionRequest};
use hodei_trust_policy::service::PromotionService;

/// Where the context of a subject comes from.
///
/// The context is the truth about the subject --the dimensions of its
/// capsule-- and the adapter asks for it instead of inventing it: a
/// reevaluation that decides with a context it made up is not a
/// reevaluation.
#[async_trait]
pub trait TrustContextSource: Send + Sync {
    /// The context of a subject, with the facts of the risk that are
    /// known about it.
    async fn context_of(
        &self,
        subject: &str,
        critical_reachable: u32,
        at: DateTime<Utc>,
    ) -> Result<TrustContext, String>;
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct IntentDecisionCorrelation {
    version: u8,
    identity: String,
    request: Reevaluation,
    superseded_applied: Option<String>,
}

/// The reevaluation over the real promotion service.
pub struct PromotionDecisionRequester {
    service: Arc<PromotionService>,
    store: Arc<dyn DecisionStore>,
    contexts: Arc<dyn TrustContextSource>,
    /// The book the grants live in. A reevaluation that denies has to
    /// take back what the denied decision granted; without a book the
    /// adapter can record the truth but not enforce it, and it says so
    /// instead of pretending.
    ledger: Option<Arc<dyn TrustLedger>>,
    policy_id: String,
    distribution: String,
    principal: String,
}

impl PromotionDecisionRequester {
    /// Derives the new decision key injectively from a persisted native intent
    /// identity, in a namespace disjoint from every legacy reevaluation key.
    pub fn decision_id_for_intent(identity: &str) -> DecisionId {
        let encoded: String = identity.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
        DecisionId::new(format!("dec-intent-v2-{encoded}"))
    }

    /// The adapter with everything it needs to decide.
    pub fn new(
        service: Arc<PromotionService>,
        store: Arc<dyn DecisionStore>,
        contexts: Arc<dyn TrustContextSource>,
        policy_id: impl Into<String>,
        distribution: impl Into<String>,
        principal: impl Into<String>,
    ) -> Self {
        Self {
            service,
            store,
            contexts,
            ledger: None,
            policy_id: policy_id.into(),
            distribution: distribution.into(),
            principal: principal.into(),
        }
    }

    /// The adapter that can also enforce its decision: the book where
    /// the grants of the promoted decisions live.
    pub fn with_ledger(mut self, ledger: Arc<dyn TrustLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// The account of a subject.
    ///
    /// The subject is an HRN and the HRN carries the account, so the
    /// adapter does not invent it or look for it by hand: it reads it from the canonical
    /// parser. A string split is another parser, and another parser is another
    /// grammar that nobody agreed on.
    fn the_account_of(subject: &str) -> Result<String, String> {
        kernel::Hrn::from_string(subject)
            .map(|one| one.account_id().to_string())
            .ok_or_else(|| format!("the subject {subject} is not a canonical HRN"))
    }
}

#[async_trait]
impl DecisionRequester for PromotionDecisionRequester {
    async fn request_reevaluation_for_intent(&self, identity: &str, request: Reevaluation) -> Result<String, String> {
        if identity.is_empty() { return Err("the native intent identity is empty".into()); }
        let account = Self::the_account_of(&request.subject)?;
        // Hex is injective over the complete native identity and stays within
        // the string key vocabulary. The prefix is disjoint from legacy IDs.
        let id = Self::decision_id_for_intent(identity);
        let existing = self.store.get(&id).await.map_err(|error| error.to_string())?;
        let decision = match existing {
            Some(decision) => decision,
            None => {
                let context = self.contexts.context_of(&request.subject, request.advisories.len() as u32, request.at).await?;
                if context.subject.hrn != request.subject {
                    return Err("the context does not belong to the requested subject".into());
                }
                let previous = self.store.list_for_subject(&account, &request.subject).await.map_err(|error| error.to_string())?;
                let correlation = IntentDecisionCorrelation {
                    version: 2,
                    identity: identity.to_string(),
                    request: request.clone(),
                    superseded_applied: previous.first().filter(|decision| decision.applied).map(|decision| decision.id.as_str().to_string()),
                };
                let correlation = serde_json::to_string(&correlation).map_err(|error| error.to_string())?;
                let promotion = PromotionRequest::new(correlation, self.principal.clone(), account.clone(), request.subject.clone(), self.distribution.clone(), request.at);
                let outcome = self.service.request_promotion(id.clone(), promotion, AuthorizationResult::Permit, context, &self.policy_id).await.map_err(|error| error.to_string())?;
                if matches!(outcome, hodei_trust_policy::promotion::PromotionOutcome::Failed(hodei_trust_policy::promotion::PromotionFailure::NoTarget)) {
                    return Err("the intent reevaluation has no promotion target".into());
                }
                self.store.get(&id).await.map_err(|error| error.to_string())?
                    .ok_or_else(|| "the intent decision was not persisted".to_string())?
            }
        };
        let correlation: IntentDecisionCorrelation = serde_json::from_str(decision.correlation_id()).map_err(|error| format!("the intent decision correlation is invalid: {error}"))?;
        if correlation.version != 2 || correlation.identity != identity || correlation.request != request
            || decision.id != id || decision.request.subject != request.subject
            || decision.request.account != account || decision.request.principal != self.principal
            || decision.request.distribution != self.distribution || decision.request.requested_at != request.at
            || decision.context.subject.hrn != request.subject {
            return Err("the immutable decision does not answer the original intent request".into());
        }
        // A persisted denial may have crashed before revocation. Its saved
        // correlation, not today's latest decision, identifies that work.
        if !decision.advanced() {
            if let Some(previous_id) = correlation.superseded_applied {
                let ledger = self.ledger.as_ref().ok_or_else(|| "the denied intent decision has no revocation ledger".to_string())?;
                ledger.revoke_decision_for_account(&account, &previous_id, &self.principal,
                    &format!("reevaluation:{}", request.reason_label()), decision.request.requested_at)
                    .await.map_err(|error| error.to_string())?;
            }
        }
        Ok(id.as_str().to_string())
    }

    async fn request_reevaluation(&self, request: Reevaluation) -> Result<String, String> {
        let account = Self::the_account_of(&request.subject)?;

        // The context of the subject, with the facts of the risk.
        let context = self
            .contexts
            .context_of(
                &request.subject,
                request.advisories.len() as u32,
                request.at,
            )
            .await?;

        // The context is about THE SUBJECT of the reevaluation, and not
        // about the one the source felt like answering: if the context does not
        // name the subject, the reevaluation decides about another, and a
        // decision about another is not a decision.
        if context.subject.hrn != request.subject {
            return Err(format!(
                "the context returned is for {} and not for the subject {}",
                context.subject.hrn, request.subject
            ));
        }

        // The decision that is replaced, if there was one. The new
        // decision says which one it replaces: without that, a decision that
        // goes from ALLOW to DENY cannot be explained.
        let previous = self
            .store
            .list_for_subject(&account, &request.subject)
            .await
            .map_err(|error| error.to_string())?;
        let correlation = previous
            .first()
            .map(|decision| decision.id.as_str().to_string())
            .unwrap_or_else(|| format!("reevaluation:{}", request.subject));

        // The decision that was in force and had a real effect: if the
        // reevaluation refuses, it is the concession of this one that has
        // to be taken back. Recorded before the account moves away.
        let superseded_applied = previous
            .first()
            .filter(|decision| decision.applied)
            .map(|decision| decision.id.as_str().to_string());
        let the_account = account.clone();

        let id = DecisionId::new(format!(
            "dec-{}:{}",
            request.reason_label(),
            request.subject.replace(':', "-")
        ));

        let promotion = PromotionRequest::new(
            correlation,
            self.principal.clone(),
            account,
            request.subject.clone(),
            self.distribution.clone(),
            request.at,
        );

        // The authorization of the reevaluation is the system's own: the
        // decision is reevaluated because the truth changed, and not
        // because somebody asked.
        let outcome = self
            .service
            .request_promotion(
                id.clone(),
                promotion,
                AuthorizationResult::Permit,
                context,
                &self.policy_id,
            )
            .await
            .map_err(|error| error.to_string())?;

        // A promotion that is REFUSED is not a failure of the
        // reevaluation: the reevaluation is exactly the decision, and a
        // decision that denies is a decision that was taken. The only
        // failure is the one where there was no target and therefore no
        // decision at all.
        match outcome {
            hodei_trust_policy::promotion::PromotionOutcome::Failed(
                hodei_trust_policy::promotion::PromotionFailure::NoTarget,
            ) => Err(format!(
                "the reevaluation of {} did not produce a decision",
                request.subject
            )),
            hodei_trust_policy::promotion::PromotionOutcome::Failed(
                hodei_trust_policy::promotion::PromotionFailure::Refused,
            ) => {
                // The truth changed and the new truth refuses: the
                // concession of the refused decision has to be taken
                // back now, or the serving path would keep serving
                // bytes under a decision that no longer holds.
                if let Some(previous_id) = superseded_applied {
                    let ledger = self.ledger.as_ref().ok_or_else(|| {
                        format!(
                            "the reevaluation of {} refuses decision {previous_id} but there is no ledger to revoke it",
                            request.subject
                        )
                    })?;
                    ledger
                        .revoke_decision_for_account(
                            &the_account,
                            &previous_id,
                            &format!("reevaluation:{}", request.reason_label()),
                            &format!("{} reevaluated at {}", request.reason_label(), request.at),
                            request.at,
                        )
                        .await
                        .map_err(|error| {
                            format!(
                                "the reevaluation of {} could not revoke {previous_id}: {error}",
                                request.subject
                            )
                        })?;
                }
                Ok(id.as_str().to_string())
            }
            hodei_trust_policy::promotion::PromotionOutcome::Promoted => {
                Ok(id.as_str().to_string())
            }
        }
    }
}

/// The name of a reason, for the identifier of the decision.
trait ReasonLabel {
    /// The name of the reason.
    fn reason_label(&self) -> &'static str;
}

impl ReasonLabel for Reevaluation {
    fn reason_label(&self) -> &'static str {
        match self.reason {
            hodei_reactive::reactions::ReasonCode::VulnerabilityImpacted => "vulnerability",
            hodei_reactive::reactions::ReasonCode::ExceptionExpired => "expired",
            hodei_reactive::reactions::ReasonCode::TrustRootRotated => "root-rotation",
        }
    }
}

/// The context of a subject that has no capsule.
///
/// It is the honest answer when there is no evidence: a context with no
/// dimensions and the facts of the risk. The policy that requires
/// dimensions will say that they are missing, and the decision will be
/// the one that says so.
pub struct EmptyContextSource;

#[async_trait]
impl TrustContextSource for EmptyContextSource {
    async fn context_of(
        &self,
        subject: &str,
        critical_reachable: u32,
        at: DateTime<Utc>,
    ) -> Result<TrustContext, String> {
        Ok(TrustContext {
            version: hodei_trust_policy::context::TRUST_CONTEXT_VERSION.to_string(),
            subject: hodei_trust_policy::context::SubjectFact {
                hrn: subject.to_string(),
                digest: None,
            },
            target: hodei_trust_policy::context::TargetEnvironment::Production,
            dimensions: Vec::new(),
            capsule_hash: None,
            risk: hodei_trust_policy::context::RiskFacts {
                critical_known: critical_reachable,
                critical_reachable,
                exposure: hodei_trust_policy::context::Exposure::Internal,
                vex_accepted: 0,
                established: critical_reachable > 0,
                risk_version: 0,
            },
            exceptions: Vec::new(),
            evidence_ids: Vec::new(),
            assembled_at: at,
        })
    }
}

#[cfg(test)]
mod the_account_of_tests {
    use super::PromotionDecisionRequester;

    /// A canonical HRN v2, with region, says the account in its place.
    #[test]
    fn a_canonical_hrn_with_region_says_its_account() {
        let account = PromotionDecisionRequester::the_account_of(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-1.0.0",
        )
        .expect("un HRN canonico");
        assert_eq!(account, "acme");
    }

    /// A v1 alias, without region, is the same HRN and says the same account.
    #[test]
    fn a_v1_alias_without_region_says_its_account_too() {
        let account = PromotionDecisionRequester::the_account_of(
            "hrn:hodei:artifacts::acme:Artifact/app-1.0.0",
        )
        .expect("un HRN canonico");
        assert_eq!(account, "acme");
    }

    /// What is not a canonical HRN says no account at all: it is an error,
    /// not an empty string that the flow ignores.
    #[test]
    fn a_subject_that_is_not_an_hrn_is_an_error() {
        for impostor in ["", "app-1.0.0", "hrn:", "hrn:hodei"] {
            let outcome = PromotionDecisionRequester::the_account_of(impostor);
            assert!(
                outcome.is_err(),
                "{impostor:?} no es un HRN canonico: {outcome:?}"
            );
        }
    }
}
