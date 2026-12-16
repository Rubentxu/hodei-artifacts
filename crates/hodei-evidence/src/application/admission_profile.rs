//! The producer profile of an admission: what a principal may admit,
//! and what the server fixes about it.
//!
//! The admission of already-stored content through a producer profile
//! is fail-closed: a principal the deployment gave no profile admits
//! nothing, and the refusal is the Unconfigured verdict, not a silent
//! empty allowance. The profile is data of the deployment — the wiring
//! carries it, and no delivery can add to it.
//!
//! What the CLIENT declares is narrow: which already-stored content it
//! offers, and which of its allowed evidence kinds the offer is. What
//! the SERVER fixes is everything else: the tenant the evidence belongs
//! to (the account of the verified principal), how far its verification
//! goes (the profile's grant), how it was normalized (the server's own
//! reading), and which relation the graph accredits for it (the
//! profile's grant). A client never names a tenant and never names a
//! relation: those two are the server's to say.

use crate::domain::evidence::{EvidenceType, EvidenceVerification};
use crate::domain::graph::RelationType;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// One allowance of a producer profile: one kind of evidence the
/// principal may admit, with the verification the server records for it
/// and the relation the server accredits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdmissionAllowance {
    /// The kind of evidence the allowance admits.
    pub evidence_type: EvidenceType,
    /// How far the verification of an admitted evidence goes. The
    /// server records this as the verification of the acceptance: the
    /// client cannot raise or lower it.
    pub verification: EvidenceVerification,
    /// The relation the server accredits for an admitted evidence, as
    /// the edge `subject -[relation]-> evidence`. An allowance without
    /// an accredited relation admits evidence that carries no edge:
    /// the graph holds the evidence node and nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accredited_relation: Option<RelationType>,
}

impl AdmissionAllowance {
    /// An allowance whose verification is the one the server
    /// performed itself: the platform read the content and vouched
    /// for the digest match.
    pub fn platform_verified(evidence_type: EvidenceType) -> Self {
        Self {
            evidence_type,
            verification: EvidenceVerification::verified("platform-digest"),
            accredited_relation: Some(RelationType::DescribedBy),
        }
    }

    /// The allowance of the Kubernetes deployment collector (HSP-475):
    /// the platform's own collector observed the deployment through
    /// the authenticated Kubernetes API and accredited the digest of
    /// a running pod, and the server fixes both the verification
    /// (`kubernetes-api`) and the accredited relation
    /// (`DeployedAs`, artifact to deployment).
    pub fn observed_deployment() -> Self {
        Self {
            evidence_type: EvidenceType::DeploymentObservation,
            verification: EvidenceVerification::verified("kubernetes-api"),
            accredited_relation: Some(RelationType::DeployedAs),
        }
    }

    /// An allowance whose verification is a declaration: the content
    /// was accepted and nothing was verified about it.
    pub fn declared(evidence_type: EvidenceType) -> Self {
        Self {
            evidence_type,
            verification: EvidenceVerification::unverified(),
            accredited_relation: None,
        }
    }
}

/// The producer profile of one principal: what it may admit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProducerProfile {
    /// The subject of the principal the profile is bound to, as the
    /// verified context names it.
    pub principal: String,
    /// The allowances of the profile.
    pub allowances: Vec<AdmissionAllowance>,
}

impl ProducerProfile {
    /// The allowance of the profile for one kind of evidence, when the
    /// profile admits that kind.
    pub fn allowance_for(&self, evidence_type: &EvidenceType) -> Option<&AdmissionAllowance> {
        self.allowances
            .iter()
            .find(|allowance| &allowance.evidence_type == evidence_type)
    }
}

/// The registry of the producer profiles of the deployment.
///
/// The registry is built once by the wiring and asked by every
/// admission. It holds no store and no clock: it is the deployment's
/// own word about its producers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdmissionProfileRegistry {
    /// The profiles, one per principal.
    pub profiles: Vec<ProducerProfile>,
}

impl AdmissionProfileRegistry {
    /// A registry of profiles.
    pub fn new(profiles: Vec<ProducerProfile>) -> Self {
        Self { profiles }
    }

    /// The profile of one principal, when the deployment gave it one.
    pub fn profile_of(&self, principal: &str) -> Option<&ProducerProfile> {
        self.profiles.iter().find(|profile| profile.principal == principal)
    }

    /// The decision for one admission offer.
    ///
    /// Fail-closed in both directions: a principal without a profile
    /// is `Unconfigured` — the deployment does not know this producer
    /// — and a principal with a profile that does not admit the kind
    /// is `NotAllowed` — the deployment knows the producer, and it
    /// does not admit this.
    pub fn decide(
        &self,
        principal: &str,
        evidence_type: &EvidenceType,
    ) -> ProfileDecision<'_> {
        match self.profile_of(principal) {
            None => ProfileDecision::Unconfigured,
            Some(profile) => match profile.allowance_for(evidence_type) {
                None => ProfileDecision::NotAllowed,
                Some(allowance) => ProfileDecision::Allowed(allowance),
            },
        }
    }
}

/// What a profile decision decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileDecision<'a> {
    /// The deployment gave the principal no profile: it admits
    /// nothing, and this is the refusal the deployment meant.
    Unconfigured,
    /// The principal has a profile, and the profile does not admit
    /// this kind of evidence.
    NotAllowed,
    /// The admission is allowed under this allowance: the server fixes
    /// the verification, the normalization and the accredited relation
    /// from it.
    Allowed(&'a AdmissionAllowance),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::evidence::EvidenceType;

    /// A principal without a profile fails closed: the decision is
    /// Unconfigured, and unknown is not an empty permission.
    #[test]
    fn a_principal_without_a_profile_fails_closed() {
        let registry = AdmissionProfileRegistry::default();
        assert_eq!(
            registry.decide("hrn:hodei:artifacts::iam:user/scanner", &EvidenceType::Sbom),
            ProfileDecision::Unconfigured
        );
    }

    /// A principal with a profile that does not admit the kind is not
    /// allowed: knowing the producer is not admitting everything it
    /// offers.
    #[test]
    fn a_profile_that_does_not_admit_the_kind_refuses() {
        let registry = AdmissionProfileRegistry::new(vec![ProducerProfile {
            principal: "scanner".to_string(),
            allowances: vec![AdmissionAllowance::platform_verified(EvidenceType::Sbom)],
        }]);
        assert_eq!(
            registry.decide("scanner", &EvidenceType::ScanResult),
            ProfileDecision::NotAllowed
        );
    }

    /// The allowed admission carries the allowance the server fixes
    /// the rest from: the verification and the accredited relation are
    /// the profile's, never the client's.
    #[test]
    fn an_allowed_admission_carries_the_server_fixed_allowance() {
        let registry = AdmissionProfileRegistry::new(vec![ProducerProfile {
            principal: "scanner".to_string(),
            allowances: vec![
                AdmissionAllowance::platform_verified(EvidenceType::Sbom),
                AdmissionAllowance::declared(EvidenceType::ScanResult),
            ],
        }]);
        let ProfileDecision::Allowed(allowance) =
            registry.decide("scanner", &EvidenceType::Sbom)
        else {
            panic!("the sbom kind is allowed");
        };
        assert!(allowance.verification.proves());
        assert_eq!(
            allowance.accredited_relation,
            Some(RelationType::DescribedBy)
        );
        let ProfileDecision::Allowed(declared) =
            registry.decide("scanner", &EvidenceType::ScanResult)
        else {
            panic!("the scan result kind is allowed");
        };
        assert!(!declared.verification.proves());
        assert_eq!(declared.accredited_relation, None);
    }
}
