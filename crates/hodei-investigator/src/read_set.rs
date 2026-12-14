//! The investigator's read-set.
//!
//! The primitive lives in [`hodei_evidence::domain::read_set`] because it is
//! shared DOMAIN: the investigator uses it to seal what it read
//! and the simulation uses it to pin the base on which it evaluates. This
//! module is the investigator's entry point and defines nothing:
//! it re-exports the same primitive, so that a manifest written by
//! one verifies that of the other.

pub use hodei_evidence::domain::read_set::{ReadKind, ReadSet, ReadStamp};

use crate::freshness::{
    EvaluationStamp, EVALUATION_EVALUATOR_RESOURCE, EVALUATION_SPEC_RESOURCE,
    EVALUATION_SOURCE, evaluation_root_resource,
};

/// The read-set's declaration of the trust evaluation it was made
/// under, and the analysis key that carries it.
///
/// The dependency enters the mechanism that already exists: the stamps
/// go INTO the manifest (so the manifest --the analysis key's input--
/// changes when the evaluation changes), and the generations vector
/// takes the evaluation source like it takes the graph's. Nothing is
/// said on a parallel side.
pub trait TrustEvaluationDeclaration {
    /// Declares the evaluation the conclusion was made under: one
    /// policy stamp per dependency it names (the specification, the
    /// evaluator, each pinned root) and the version of the source it
    /// read. Declaring it twice says it once.
    fn declare_trust_evaluation(&mut self, evaluation: &EvaluationStamp);

    /// Whether the manifest declares the trust evaluation as a
    /// dependency. A conclusion that does not declare it is not asked
    /// about it: the change of a source foreign to the result does not
    /// invalidate it.
    fn declares_trust_evaluation(&self) -> bool;

    /// The analysis key's input: the canonical manifest, with the
    /// declared evaluation dependency inside it. Two analyses of the
    /// same content under different evaluator versions do NOT share a
    /// key, and two under the same evaluation do.
    fn analysis_key_input(&self) -> String;
}

impl TrustEvaluationDeclaration for ReadSet {
    fn declare_trust_evaluation(&mut self, evaluation: &EvaluationStamp) {
        self.read(ReadStamp::policy(
            EVALUATION_SPEC_RESOURCE,
            evaluation.slsa_spec_version.clone(),
        ));
        self.read(ReadStamp::policy(
            EVALUATION_EVALUATOR_RESOURCE,
            evaluation.evaluator_version.clone(),
        ));
        for (root_id, digest) in &evaluation.trust_roots {
            self.read(ReadStamp::policy(
                evaluation_root_resource(root_id),
                digest.clone(),
            ));
        }
        self.generation(EVALUATION_SOURCE, evaluation.generation_value());
    }

    fn declares_trust_evaluation(&self) -> bool {
        self.stamps.iter().any(|stamp| {
            stamp.kind == ReadKind::Policy
                && (stamp.resource == EVALUATION_SPEC_RESOURCE
                    || stamp.resource == EVALUATION_EVALUATOR_RESOURCE
                    || stamp.resource.starts_with("slsa/root/"))
        })
    }

    fn analysis_key_input(&self) -> String {
        let mut manifest = self.manifest();
        // The evaluation source's generation is already in the manifest
        // when it was declared; the canonical evaluation goes in when it
        // was declared as stamps only. Both end in the same key input.
        if self.declares_trust_evaluation() {
            let mut evaluation_values: Vec<String> = self
                .stamps
                .iter()
                .filter(|stamp| stamp.kind == ReadKind::Policy)
                .filter(|stamp| {
                    stamp.resource == EVALUATION_SPEC_RESOURCE
                        || stamp.resource == EVALUATION_EVALUATOR_RESOURCE
                        || stamp.resource.starts_with("slsa/root/")
                })
                .map(|stamp| format!("{}={}", stamp.resource, stamp.verified_by))
                .collect();
            evaluation_values.sort();
            manifest.push_str(&format!(" evaluation={}", evaluation_values.join(";")));
        }
        manifest
    }
}
