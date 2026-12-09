//! The policy the store runs on: one answer per question, asked once.
//!
//! The declared matrix ([`crate::capabilities`]) says what a backend
//! family does. This module says what THIS store therefore does with
//! it. The two are different things, and the difference used to live in
//! the store: every route that needed to know whether a condition could
//! travel wrote the question again, in its own words, against the
//! matrix. A change of policy therefore had to be answered again in the
//! reaper, in the write session, in the counters and in the read route
//! -- four answers to one fact, free to disagree with each other.
//!
//! Here the answer lives in one place. The store asks a question by its
//! domain name -- "may the create-if-absent condition travel?", "may the
//! collector condition on a version marker?" -- and gets a TYPED answer:
//! a condition that travels or does not, an operation that is available
//! or forbidden with the reason it is forbidden. The routes apply the
//! answer; none of them derives it.
//!
//! Two things follow from the typing, and both are the point of the
//! module:
//!
//! - A route cannot read a missing accreditation as a permission. The
//!   answers are not booleans: `Unconditioned` and `Unavailable` are
//!   different refusals with different consequences, and a route that
//!   needs the second cannot mistake the first for it.
//! - A change of policy is a change of this module. The matrix changes
//!   its states; the questions stay; the answers follow. The reaper,
//!   the write session, the counters and the read route keep asking the
//!   same questions and read the new answers without being edited.
//!
//! The version the deployment declares is part of the policy, not of
//! the callers: an accreditation travels only where the declaration's
//! anchor covers the running version, and a deployment that asserts
//! nothing inherits the anchor. Both the store and the sessions it
//! opens hold the SAME policy, so a session and its store can never
//! disagree about what is accredited.

use crate::capabilities::{S3Capabilities, S3Operation};

/// The answer about a condition that may travel with an operation.
///
/// The two answers are not a yes and a no. A condition the declaration
/// does not accredit is not a permission to send it anyway and believe
/// the answer: it is a permission to send the operation WITHOUT it, and
/// to settle the difference by looking at the destination afterwards.
/// The reason travels with the refusal, so every refusal quotes the
/// same phrase -- the profile, the operation and the state the
/// declaration gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TheCondition {
    /// The condition travels, and the operation's answer may be
    /// believed: the declaration accredits it for the version the
    /// deployment declares it runs.
    Conditioned,
    /// The condition does not travel: the operation runs without it and
    /// its answer proves nothing about what the condition would have
    /// proven. The reason names the profile, the operation and the
    /// declared state.
    Unconditioned { reason: String },
}

impl TheCondition {
    /// Whether the condition travels with the operation.
    pub(crate) fn travels(&self) -> bool {
        matches!(self, Self::Conditioned)
    }
}

/// The answer about an operation that may not travel at all.
///
/// Some absences are not a weaker request but a forbidden claim: without
/// a version marker there is nothing to condition on, and without a
/// conditional delete there is nothing that proves the deletion hit the
/// marked version. The store refuses those, and it names the profile,
/// the operation and the declared state in the refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TheAvailability {
    /// The operation may be sent, and its answer believed.
    Available,
    /// The operation may not be sent: the store refuses the claim it
    /// carries. The reason names the profile, the operation and the
    /// declared state.
    Unavailable { reason: String },
}

impl TheAvailability {
    /// Whether the operation may travel.
    pub(crate) fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// The policy of one store: the declared matrix, bound to the version
/// the deployment declares the endpoint runs.
#[derive(Debug, Clone)]
pub(crate) struct S3Policy {
    /// The declared matrix of the profile: what the backend family does.
    capabilities: S3Capabilities,
    /// The version the deployment declares the endpoint runs. `None`
    /// asserts nothing and inherits the declaration's anchor.
    running: Option<String>,
}

impl S3Policy {
    /// The policy of a store: the declared matrix of its profile, bound
    /// to the version the deployment declares it runs.
    pub(crate) fn new(capabilities: S3Capabilities, running: Option<String>) -> Self {
        Self {
            capabilities,
            running,
        }
    }

    /// The declared matrix this policy reads. The report of what the
    /// profile does NOT accredit is drawn from it; no decision is.
    pub(crate) fn capabilities(&self) -> &S3Capabilities {
        &self.capabilities
    }

    /// Whether the declaration accredits the operation for the version
    /// the deployment runs. This is the ONE rule of the policy: an
    /// accreditation travels only where the anchor covers the declared
    /// version, and unknown is not a pass.
    fn accredits(&self, operation: S3Operation) -> bool {
        self.capabilities
            .accredits_on(operation, self.running.as_deref())
    }

    /// The refusal of an operation the declaration does not accredit:
    /// the profile, the operation and the state the declaration gives
    /// it, in the one phrase every refusal quotes.
    fn the_refusal(&self, operation: S3Operation) -> String {
        format!(
            "the backend profile '{}' does not accredit `{}` (declared state: {})",
            self.capabilities.profile().name(),
            operation.as_str(),
            self.capabilities.state(operation).as_str(),
        )
    }

    /// The answer about a condition: it travels where the declaration
    /// accredits it, and it does not travel -- with the reason -- where
    /// it does not.
    fn the_condition(&self, operation: S3Operation) -> TheCondition {
        if self.accredits(operation) {
            TheCondition::Conditioned
        } else {
            TheCondition::Unconditioned {
                reason: self.the_refusal(operation),
            }
        }
    }

    /// The answer about an operation that may not travel at all: it is
    /// available where the declaration accredits it, and it is
    /// forbidden -- with the reason -- where it does not.
    fn the_availability(&self, operation: S3Operation) -> TheAvailability {
        if self.accredits(operation) {
            TheAvailability::Available
        } else {
            TheAvailability::Unavailable {
                reason: self.the_refusal(operation),
            }
        }
    }

    /// May the create-if-absent condition travel with a write, and may
    /// its refusal be believed? Where it does not travel the write is
    /// plain, and the destination is settled by looking at it.
    pub(crate) fn the_create_if_absent(&self) -> TheCondition {
        self.the_condition(S3Operation::ConditionalPut)
    }

    /// May the part's checksum travel with the part, so the server
    /// checks the bytes and not only the client?
    pub(crate) fn the_part_checksum(&self) -> TheCondition {
        self.the_condition(S3Operation::PartChecksum)
    }

    /// May the multipart complete carry the create-if-absent condition,
    /// so the publication's atomic point is one the server proves?
    pub(crate) fn the_conditional_complete(&self) -> TheCondition {
        self.the_condition(S3Operation::ConditionalMultipartComplete)
    }

    /// May the copy's destination carry the create-if-absent condition,
    /// so the copy only goes in where the destination was free?
    pub(crate) fn the_conditional_copy_destination(&self) -> TheCondition {
        self.the_condition(S3Operation::ConditionalCopyDestination)
    }

    /// May the copy's source carry the version condition, so the copy
    /// moves the marked version and not another one?
    pub(crate) fn the_conditional_copy_source(&self) -> TheCondition {
        self.the_condition(S3Operation::ConditionalCopySource)
    }

    /// May the object's digest stamp travel, so the next publication can
    /// read the head and know what to expect?
    pub(crate) fn the_digest_stamp(&self) -> TheCondition {
        self.the_condition(S3Operation::DigestStamp)
    }

    /// May the collector delete a blob conditionally, so the deletion
    /// provably hits the marked version? Where it may not, the
    /// collector's pass limits itself and touches nothing.
    pub(crate) fn the_conditional_delete(&self) -> TheAvailability {
        self.the_availability(S3Operation::ConditionalDelete)
    }

    /// Is there a version marker to condition on at all? Where there is
    /// none, the collector cannot condition and is told so.
    pub(crate) fn the_version_marker(&self) -> TheAvailability {
        self.the_availability(S3Operation::VersionMarker)
    }

    /// May an in-flight multipart be resumed from its handle? Where it
    /// may not, the upload is redone: half a truth is worse than none.
    pub(crate) fn the_multipart_resume(&self) -> TheAvailability {
        self.the_availability(S3Operation::MultipartResume)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::S3BackendProfile;

    /// The conservative profile accredits nothing: every condition does
    /// not travel and every operation is forbidden. Unknown is not a
    /// pass, and the refusal names the profile and the state.
    #[test]
    fn the_conservative_profile_accredits_nothing() {
        let policy = S3Policy::new(S3Capabilities::for_profile(S3BackendProfile::Unknown), None);
        for condition in [
            policy.the_create_if_absent(),
            policy.the_part_checksum(),
            policy.the_conditional_complete(),
            policy.the_conditional_copy_destination(),
            policy.the_conditional_copy_source(),
            policy.the_digest_stamp(),
        ] {
            assert!(
                !condition.travels(),
                "the conservative profile sends no condition: {condition:?}"
            );
        }
        for availability in [
            policy.the_conditional_delete(),
            policy.the_version_marker(),
            policy.the_multipart_resume(),
        ] {
            assert!(
                !availability.is_available(),
                "the conservative profile forbids the operation: {availability:?}"
            );
        }
    }

    /// The reference service documents the whole family: every
    /// condition travels and every operation is available.
    #[test]
    fn the_accredited_profile_answers_the_other_way() {
        let policy = S3Policy::new(S3Capabilities::for_profile(S3BackendProfile::Aws), None);
        assert!(policy.the_create_if_absent().travels());
        assert!(policy.the_part_checksum().travels());
        assert!(policy.the_conditional_complete().travels());
        assert!(policy.the_conditional_copy_destination().travels());
        assert!(policy.the_conditional_copy_source().travels());
        assert!(policy.the_digest_stamp().travels());
        assert!(policy.the_conditional_delete().is_available());
        assert!(policy.the_version_marker().is_available());
        assert!(policy.the_multipart_resume().is_available());
    }

    /// The declared version is part of the policy: a version the
    /// anchor does not cover accredits nothing, and the store falls
    /// back to the conservative path without anybody else deciding it.
    #[test]
    fn a_version_the_anchor_does_not_cover_accredits_nothing() {
        let policy = S3Policy::new(
            S3Capabilities::for_profile(S3BackendProfile::Localstack),
            Some("4.13".to_owned()),
        );
        assert!(
            !policy.the_create_if_absent().travels(),
            "a version behind the anchor is another backend: nothing travels"
        );
        assert!(
            !policy.the_conditional_delete().is_available(),
            "and nothing is forbidden silently: the collector limits itself"
        );
        let covered = S3Policy::new(
            S3Capabilities::for_profile(S3BackendProfile::Localstack),
            Some("4.14".to_owned()),
        );
        assert!(
            covered.the_create_if_absent().travels(),
            "the anchored version itself is covered"
        );
    }

    /// The refusal names the profile, the operation and the state the
    /// declaration gives it: the answer is the same phrase everywhere,
    /// and a route that only applies it never writes it again.
    #[test]
    fn the_refusal_names_the_profile_the_operation_and_the_state() {
        let policy = S3Policy::new(S3Capabilities::for_profile(S3BackendProfile::Garage), None);
        let TheAvailability::Unavailable { reason } = policy.the_version_marker() else {
            panic!("the version marker of a profile that forbids it is not available");
        };
        assert!(
            reason.contains("garage"),
            "the reason names the profile: {reason}"
        );
        assert!(
            reason.contains("version marker"),
            "and the operation: {reason}"
        );
        assert!(
            reason.contains("unknown"),
            "and the declared state: {reason}"
        );
    }

    /// The policy is a function of the declaration and the declared
    /// version, and of nothing else: the same inputs answer the same,
    /// which is what lets a store and its sessions share one policy
    /// instead of two copies of the rule.
    #[test]
    fn the_same_declaration_answers_the_same() {
        let one = S3Policy::new(
            S3Capabilities::for_profile(S3BackendProfile::Garage),
            Some("main-v2".to_owned()),
        );
        let other = S3Policy::new(
            S3Capabilities::for_profile(S3BackendProfile::Garage),
            Some("main-v2".to_owned()),
        );
        assert_eq!(one.the_create_if_absent(), other.the_create_if_absent());
        assert_eq!(one.the_multipart_resume(), other.the_multipart_resume());
        assert_eq!(one.the_conditional_delete(), other.the_conditional_delete());
    }
}
