//! The SLSA build levels as an **evaluation** over the SLSA v1.2
//! requirements matrix, never as an existence check.
//!
//! The earlier reading of provenance checked the signature and bound the
//! subject; what a policy could then ask was "is the provenance valid".
//! The question this module adds is the one the specification actually
//! poses: **which level may Hodei assert, and on what did each
//! requirement get its verdict?** A JSON file that says
//! `https://slsa.dev/provenance/v1` asserts nothing by itself: the level
//! is the conjunction of the requirements, and a requirement nobody
//! evaluated is a gap, not a pass.
//!
//! The ladder follows the SLSA v1.2 build requirements
//! (slsa.dev/spec/v1.2):
//!
//! - **L1** -- the provenance **exists**: a readable SLSA v1 statement
//!   that identifies the artifact and the builder, and meets the
//!   consumer's expectations. No signature and no hosted platform are
//!   required at this level.
//! - **L2** -- L1 and the provenance is **authentic** (signed, so the
//!   consumer can authenticate it) and the build platform is **hosted**.
//!   Hodei evaluates the platform's identity through the issuer pin,
//!   which is a requirement over the standard, and it is marked as one.
//! - **L3** -- L2 and the provenance is **unforgeable** (the platform's
//!   own identity produced it, not a tenant that could say anything about
//!   anything) and the build platform is **isolated** in the SLSA v1.2
//!   sense: concurrent builds cannot influence each other, a build
//!   cannot reach platform secrets, nothing persists into a subsequent
//!   build's environment, and the build cache cannot be poisoned across
//!   builds.
//!
//! Isolation is not hermeticity. SLSA v1.2 says so explicitly: the
//! isolated requirement "is not to be confused with Hermetic, which
//! roughly means that the build ran with no network access", and no
//! build level requires hermeticity. Knowing that every declared input
//! arrived with a digest proves completeness of the declaration, not
//! isolation between builds. The current evaluator therefore keeps the
//! two properties as separate findings: `IsolatedPlatform` evaluates
//! the spec's `isolated_platform` through a specific isolation
//! establishment, and `HermeticBuild` evaluates Hodei's own demand
//! that the declared inputs be complete -- an extra over the standard,
//! marked as such, that also gates L3. An isolated but not hermetic
//! platform and complete inputs without isolation evidence get
//! different verdicts on different findings, never one verdict bought
//! with the other property.
//!
//! The platform guarantees -- hosted, unforgeable, isolated -- are
//! never deduced from a signature or from the statement's own words.
//! Each rests on an explicit establishment: the issuer the deployment
//! pins, the builder identity it has proven, the isolation it has
//! specifically evaluated. Where the establishment is absent the
//! requirement is **`NotEvaluated` with the gap named**. A level
//! whose requirements include a `NotEvaluated` is not asserted, and
//! neither is a level
//! whose findings omit a mandatory requirement: the level profiles
//! iterate the **complete** matrix, so an absent verdict is an absent
//! requirement, and an absent requirement is not a pass. That is the
//! AC: the JSON's
//! existence buys nothing; the verdicts buy the level; and the gaps are
//! visible instead of silently green.
//!
//! Assessments are versioned. Each records the evaluator version that
//! produced it, and it is read with **that version's matrix**: an
//! assessment recorded by an earlier evaluator is conserved with its own
//! ladder, never silently re-graded, and its conclusions do not carry
//! over until a re-evaluation under the current evaluator and the roots
//! now configured agrees with them.

use crate::domain::standards::attestation::{
    AttestationVerification, SLSA_PROVENANCE_PREDICATE_TYPE, SignatureFailure,
};
use crate::standards::trust_chain::{ChainVerification, ExpectedIdentity};
use serde::{Deserialize, Serialize};

/// The version of the SLSA specification whose requirements matrix this
/// evaluator implements: the build track at slsa.dev/spec/v1.2.
pub const SLSA_SPEC_VERSION: &str = "1.2";

/// The version of the assessor. The 3.0.0 ladder keeps the SLSA v1.2
/// alignment of 2.0.0 -- provenance exists at L1, authenticity and the
/// hosted platform at L2, unforgeable provenance and the isolated
/// platform at L3 -- and separates what 2.0.0 conflated: completeness
/// of the declared inputs is no longer read as `isolated_platform`.
/// `IsolatedPlatform` evaluates the spec requirement through a
/// specific isolation establishment, and `HermeticBuild` is Hodei's
/// own extra over the standard. Every assessment records the version
/// that produced it.
pub const SLSA_ASSESSMENT_VERSION: &str = "3.0.0";

/// The previous assessor version. Its ladder read hermeticity of the
/// declared inputs plus a completeness establishment as the isolated
/// platform. Assessments recorded by it stay readable with their own
/// matrix and citation -- conserved with the version that produced
/// them, never re-graded in place, and not current.
pub const PREVIOUS_ASSESSMENT_VERSION: &str = "2.0.0";

/// The legacy assessor version, whose ladder asked for a signature at
/// L1 and put the subject and the builder at L2. Assessments recorded by
/// it stay readable with their own matrix -- conserved with the version
/// that produced them, never re-graded in place.
pub const LEGACY_ASSESSMENT_VERSION: &str = "1.0.0";

/// What the deployment expects of the build the provenance describes.
///
/// The expectations are the policy's own words -- who the trusted builders
/// are, who issued the root, and what the deployment separately knows --
/// and the assessment refuses what the expectations do not cover. The
/// platform guarantees of the matrix are sustained by these
/// establishments, never by a signature or by the statement's words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlsaExpectations {
    /// The builder identities the policy trusts to have produced a real
    /// build. The expectation applies at every level: a builder the
    /// policy does not trust fails the ladder's floor.
    pub trusted_builder_ids: Vec<String>,
    /// The issuer the signing root had to be pinned to -- the deployment's
    /// configured identity of the **hosted** build platform whose
    /// signature L2 accepts. `None` when the deployment pins no issuer:
    /// an unpinned issuer leaves the platform identity unevaluated, and
    /// L2 cannot be met without it.
    pub pinned_issuer: Option<String>,
    /// Whether the deployment has established -- elsewhere, not from this
    /// JSON -- that the signing identity belongs to the builder platform
    /// itself. This establishment sustains the **unforgeable**-provenance
    /// requirement of L3; a signature alone sustains nothing of it.
    pub builder_identity_proven: bool,
    /// Whether the deployment has established that the declared inputs
    /// are the whole input set -- nothing was left undeclared. This
    /// establishment sustains **hermetic completeness** (Hodei's own
    /// extra over the standard), never the isolated platform: knowing
    /// what entered a build does not show that builds were isolated
    /// from each other.
    pub hermetic_declared_complete: bool,
    /// Whether the deployment has specifically evaluated that the build
    /// platform is **isolated** in the SLSA v1.2 sense: builds that
    /// overlap in time cannot influence each other, a build cannot
    /// access platform secrets, nothing persists into a subsequent
    /// build's environment, and a build cannot poison another build's
    /// cache. This establishment alone sustains the
    /// **`isolated_platform`** requirement of L3; complete declared
    /// inputs alone sustain nothing of it, and without this evaluation
    /// the requirement stays `NotEvaluated`.
    pub isolated_platform_established: bool,
}

/// The SLSA build levels, in order, as the v1.2 build track defines them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SlsaBuildLevel {
    /// Provenance exists and meets the consumer's expectations: no
    /// signature and no hosted platform required.
    L1,
    /// L1 with authentic provenance (signed) and a hosted build platform.
    L2,
    /// L2 with unforgeable provenance and an isolated build platform.
    L3,
}

/// The requirements of the ladder, as this assessor can judge them.
///
/// Each variant carries one requirement of the SLSA v1.2 build track, or
/// one requirement of Hodei's own over it; [`SlsaRequirement::is_hodei_extra`]
/// separates the two, and [`SlsaRequirement::slsa_v12_requirement`] names
/// the spec requirement a finding evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlsaRequirement {
    /// *SLSA v1.2, L1+:* the statement reads as an in-toto SLSA v1
    /// provenance -- the provenance **exists** and describes the build.
    ProvenanceAvailable,
    /// *SLSA v1.2, all levels:* the subject the provenance names is the
    /// artifact the verification was offered for -- the exact subject the
    /// consumer expects, at every level.
    SubjectVerified,
    /// *SLSA v1.2, all levels:* the builder the provenance names is one
    /// the policy trusts -- the builder expectation, at every level.
    BuilderTrusted,
    /// *SLSA v1.2, L2+:* the PAE signature holds over the statement, so
    /// the provenance is **authentic** and the consumer can authenticate
    /// what produced it.
    ProvenanceSigned,
    /// *Hodei's own, L2+:* the signing root is pinned to the issuer the
    /// deployment associates with the hosted build platform. This is the
    /// extra over the standard by which Hodei evaluates the platform's
    /// identity beyond the signature itself.
    IssuerPinned,
    /// *SLSA v1.2, L3+:* the provenance is **unforgeable** -- the builder
    /// platform's own identity produced it. Evaluated through the
    /// deployment's establishment, never through the signature alone.
    NonFalsifiable,
    /// *SLSA v1.2, L3+:* the build platform is **isolated** -- builds
    /// cannot influence each other, platform secrets stay unreachable
    /// to a build, nothing persists from one build into the next, and
    /// the cache cannot be poisoned across builds. Evaluated through
    /// the deployment's specific isolation establishment, never
    /// through completeness of the declared inputs.
    IsolatedPlatform,
    /// *Hodei's own, L3+ under the current matrix:* the declared inputs
    /// are **complete** -- every resolved dependency carries a digest
    /// and the deployment establishes that nothing was left
    /// undeclared. SLSA v1.2 requires hermeticity at no level, so this
    /// evaluates no spec requirement; under the 2.0.0 and 1.0.0
    /// matrices it was read as `isolated_platform`, and recorded
    /// assessments keep that citation under their own version.
    HermeticBuild,
}

impl SlsaRequirement {
    /// The level that turns on this requirement under the matrix of the
    /// current assessor: the SLSA v1.2 matrix.
    pub fn minimum_level(&self) -> SlsaBuildLevel {
        self.minimum_level_in(SLSA_ASSESSMENT_VERSION)
            .expect("the current version always carries a matrix")
    }

    /// The level the requirement gated under the matrix of the given
    /// assessor version, or `None` when that version carries no matrix
    /// this evaluator knows. An assessment from an unknown version is
    /// conserved but cannot be classified, and an unknown version asserts
    /// no level.
    pub(crate) fn minimum_level_in(&self, assessor_version: &str) -> Option<SlsaBuildLevel> {
        use SlsaRequirement::{
            BuilderTrusted, HermeticBuild, IsolatedPlatform, IssuerPinned, NonFalsifiable,
            ProvenanceAvailable, ProvenanceSigned, SubjectVerified,
        };
        match assessor_version {
            // The current matrix: SLSA v1.2 with isolation and
            // hermetic completeness kept apart. The subject, the
            // builder and the consumer's expectations apply at every
            // level; the signature and the hosted platform turn L2 on;
            // unforgeable provenance, the isolated platform and
            // Hodei's hermetic-completeness extra turn L3 on.
            SLSA_ASSESSMENT_VERSION => Some(match self {
                ProvenanceAvailable | SubjectVerified | BuilderTrusted => SlsaBuildLevel::L1,
                ProvenanceSigned | IssuerPinned => SlsaBuildLevel::L2,
                NonFalsifiable | IsolatedPlatform | HermeticBuild => SlsaBuildLevel::L3,
            }),
            // The 2.0.0 matrix, kept so its recorded assessments stay
            // readable with the ladder that produced them. It had no
            // isolated-platform finding of its own: `HermeticBuild`
            // carried that requirement then, so `IsolatedPlatform`
            // gates nothing under this version and an assessment
            // recorded by it is classified exactly as it was then.
            PREVIOUS_ASSESSMENT_VERSION => match self {
                IsolatedPlatform => None,
                ProvenanceAvailable | SubjectVerified | BuilderTrusted => {
                    Some(SlsaBuildLevel::L1)
                }
                ProvenanceSigned | IssuerPinned => Some(SlsaBuildLevel::L2),
                NonFalsifiable | HermeticBuild => Some(SlsaBuildLevel::L3),
            },
            // The previous matrix, kept so its recorded assessments stay
            // readable with the ladder that produced them.
            LEGACY_ASSESSMENT_VERSION => match self {
                IsolatedPlatform => None,
                ProvenanceAvailable | ProvenanceSigned => Some(SlsaBuildLevel::L1),
                SubjectVerified | BuilderTrusted | IssuerPinned => Some(SlsaBuildLevel::L2),
                NonFalsifiable | HermeticBuild => Some(SlsaBuildLevel::L3),
            },
            _ => None,
        }
    }

    /// Whether the requirement is Hodei's own -- a demand over the SLSA
    /// v1.2 matrix, not part of it. Hodei's levels are the standard's
    /// levels **plus** these; a consumer reading a published level knows
    /// which verdicts were the spec's and which were Hodei's.
    pub fn is_hodei_extra(&self) -> bool {
        matches!(self, Self::IssuerPinned | Self::HermeticBuild)
    }

    /// Whether the requirement was Hodei's own under the matrix of the
    /// given assessor version. Under 2.0.0 and 1.0.0 only the issuer
    /// pin was an extra; `HermeticBuild` carried the spec's
    /// `isolated_platform` then and is cited as such, under its own
    /// version, never reclassified after the fact.
    pub(crate) fn is_hodei_extra_in(&self, assessor_version: &str) -> bool {
        match assessor_version {
            PREVIOUS_ASSESSMENT_VERSION | LEGACY_ASSESSMENT_VERSION => {
                matches!(self, Self::IssuerPinned)
            }
            _ => self.is_hodei_extra(),
        }
    }

    /// The SLSA v1.2 requirement this finding evaluates under the
    /// current matrix, as the build track names it. `None` for a
    /// requirement that is Hodei's own and evaluates no spec
    /// requirement: hermetic completeness is required at no SLSA level.
    pub fn slsa_v12_requirement(&self) -> Option<&'static str> {
        match self {
            Self::ProvenanceAvailable | Self::SubjectVerified | Self::BuilderTrusted => {
                Some("provenance_exists")
            }
            Self::ProvenanceSigned => Some("provenance_authentic"),
            Self::IssuerPinned => Some("hosted_platform"),
            Self::NonFalsifiable => Some("provenance_unforgeable"),
            Self::IsolatedPlatform => Some("isolated_platform"),
            Self::HermeticBuild => None,
        }
    }

    /// The SLSA v1.2 requirement this finding evaluated under the
    /// matrix of the given assessor version. The 2.0.0 and 1.0.0
    /// matrices read `HermeticBuild` as `isolated_platform`, and a
    /// recorded assessment keeps that citation under its own version:
    /// historical evidence is conserved, never re-cited in place.
    pub(crate) fn slsa_v12_requirement_in(
        &self,
        assessor_version: &str,
    ) -> Option<&'static str> {
        match assessor_version {
            PREVIOUS_ASSESSMENT_VERSION | LEGACY_ASSESSMENT_VERSION => match self {
                Self::HermeticBuild => Some("isolated_platform"),
                Self::IsolatedPlatform => None,
                other => other.slsa_v12_requirement(),
            },
            _ => self.slsa_v12_requirement(),
        }
    }
}

/// The verdict of one requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementStatus {
    /// It was evaluated and it holds.
    Met,
    /// It was evaluated and it does not hold, with the reason.
    NotMet { reason: String },
    /// It could not be evaluated from this material, and the gap says
    /// what would be needed. A gap is not a pass and never becomes one
    /// by being ignored.
    NotEvaluated { gap: String },
}

impl RequirementStatus {
    /// Whether the requirement holds.
    pub fn is_met(&self) -> bool {
        matches!(self, Self::Met)
    }

    /// The gap, when the requirement was not evaluated.
    pub fn gap(&self) -> Option<&str> {
        match self {
            Self::NotEvaluated { gap } => Some(gap),
            _ => None,
        }
    }
}

/// One requirement with its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlsaFinding {
    /// The requirement.
    pub requirement: SlsaRequirement,
    /// What the evaluation reached.
    pub status: RequirementStatus,
}

/// The complete set of requirements the ladder considers, in canonical
/// order. The level profiles iterate THIS list -- never only the
/// findings an assessment happens to carry -- so a verdict missing from
/// the findings is an absent requirement, and an absent requirement is
/// never a pass.
///
/// The identity match over every variant is exhaustive on purpose: a
/// variant added to the enum fails this build until it takes its place
/// in the canon.
fn all_requirements() -> [SlsaRequirement; 8] {
    use SlsaRequirement::{
        BuilderTrusted, HermeticBuild, IsolatedPlatform, IssuerPinned, NonFalsifiable,
        ProvenanceAvailable, ProvenanceSigned, SubjectVerified,
    };
    fn identity(requirement: SlsaRequirement) -> SlsaRequirement {
        match requirement {
            ProvenanceAvailable | SubjectVerified | BuilderTrusted | ProvenanceSigned
            | IssuerPinned | NonFalsifiable | IsolatedPlatform | HermeticBuild => requirement,
        }
    }
    [
        identity(ProvenanceAvailable),
        identity(SubjectVerified),
        identity(BuilderTrusted),
        identity(ProvenanceSigned),
        identity(IssuerPinned),
        identity(NonFalsifiable),
        identity(IsolatedPlatform),
        identity(HermeticBuild),
    ]
}

/// The requirements of the matrix an assessor version carries, in
/// canonical order. The 2.0.0 and 1.0.0 matrices had seven entries:
/// `isolated_platform` was carried by `HermeticBuild` and there was
/// no separate isolation finding to cite. Any other version is cited
/// against the current matrix.
///
/// This is public so a consumer of a recorded assessment -- the
/// passport reader, which must present a historical evaluation under
/// its own version's matrix apart from a current re-evaluation -- can
/// name the requirements that version actually carried.
pub fn requirements_for_version(assessor_version: &str) -> Vec<SlsaRequirement> {
    match assessor_version {
        PREVIOUS_ASSESSMENT_VERSION | LEGACY_ASSESSMENT_VERSION => all_requirements()
            .into_iter()
            .filter(|requirement| *requirement != SlsaRequirement::IsolatedPlatform)
            .collect(),
        _ => all_requirements().to_vec(),
    }
}

/// A requirement of a level that does not hold: the verdict the
/// assessment carries is not `Met`, or the assessment carries no verdict
/// for it at all. An absent requirement is not a pass, and it is
/// reported, never skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct UnmetRequirement {
    /// The requirement that refuses the level.
    pub requirement: SlsaRequirement,
    /// The verdict the assessment reached for it, when it carries one.
    /// `None` marks a requirement the assessment never judged: the
    /// absence itself is the refusal.
    pub verdict: Option<RequirementStatus>,
}

/// The citation an assessment makes of itself: the specification whose
/// matrix it implements, the evaluator that produced it, and the
/// normative requirements its verdicts cover. It serializes alongside
/// the findings, so a consumer of a published level knows what was
/// evaluated, against which spec version, and by which evaluator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EvaluationDescriptor {
    /// The SLSA specification version the ladder implements.
    pub slsa_spec_version: String,
    /// The version of the evaluator that produced the assessment.
    pub evaluator_version: String,
    /// Whether the evaluator is the one this build ships. `false` marks a
    /// recorded evaluation whose conclusions do not carry over until a
    /// re-evaluation under the current evaluator agrees with them.
    pub evaluator_is_current: bool,
    /// The normative requirements the ladder considers, with the level
    /// each gates under the assessment's own matrix, its origin, and the
    /// verdict reached.
    pub normative_requirements: Vec<NormativeRequirement>,
}

/// One normative requirement of the ladder, as the assessment cites it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct NormativeRequirement {
    /// The requirement as the ladder carries it.
    pub requirement: SlsaRequirement,
    /// The SLSA v1.2 requirement it evaluates, when it is one of the
    /// spec's.
    pub slsa_v12_requirement: Option<String>,
    /// The level the requirement gates under the assessment's own matrix.
    /// `None` when the assessor version carries no known matrix: the
    /// assessment is conserved but not classifiable.
    pub minimum_level: Option<SlsaBuildLevel>,
    /// Whether the requirement is Hodei's own, over the standard.
    pub is_hodei_extra: bool,
    /// The verdict the assessment reached.
    pub status: RequirementStatus,
}

/// The assessment of one provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlsaAssessment {
    /// The version of the assessor that produced it. The assessment is
    /// read with **that version's matrix**, so a recorded verdict is
    /// conserved with the ladder that reached it.
    pub assessor_version: String,
    /// The verdicts the assessment carries, one per judged requirement.
    /// The set may be incomplete -- a recorded assessment may carry
    /// fewer verdicts than the matrix demands -- and the level profiles
    /// never treat an absent verdict as a pass.
    pub findings: Vec<SlsaFinding>,
}

impl SlsaAssessment {
    /// Whether the assessment's evaluator version carries a matrix this
    /// evaluator knows. An unrecognized version is not an error to read,
    /// but it can assert nothing: no level is affirmed over a matrix the
    /// reader does not have.
    pub fn ladder_recognized(&self) -> bool {
        matches!(
            self.assessor_version.as_str(),
            SLSA_ASSESSMENT_VERSION | PREVIOUS_ASSESSMENT_VERSION | LEGACY_ASSESSMENT_VERSION
        )
    }

    /// Whether the assessment was produced by the evaluator version this
    /// build ships. A recorded assessment from another version is
    /// conserved with its own matrix, but the criterion is deterministic:
    /// its conclusions do not carry over -- not as approvals, not as
    /// levels -- until a re-evaluation under the current evaluator and
    /// the roots now configured agrees with it.
    pub fn evaluator_is_current(&self) -> bool {
        self.assessor_version == SLSA_ASSESSMENT_VERSION
    }

    /// The verdict the assessment carries for one requirement: `None`
    /// when it carries none, the shared verdict when every carried one
    /// agrees, or the first refusal when the carried verdicts contradict
    /// each other. A contradiction refuses the requirement -- a
    /// duplicated verdict never launders a refusal.
    fn carried_verdict(&self, requirement: SlsaRequirement) -> Option<RequirementStatus> {
        let mut verdicts = self
            .findings
            .iter()
            .filter(|finding| finding.requirement == requirement)
            .map(|finding| &finding.status);
        let first = verdicts.next()?.clone();
        Some(verdicts.fold(first, |acc, status| {
            if acc.is_met() && !status.is_met() {
                status.clone()
            } else {
                acc
            }
        }))
    }

    /// The highest level whose every mandatory requirement was evaluated
    /// and met, under the matrix of the assessment's own evaluator
    /// version.
    ///
    /// The level profiles iterate the **complete** matrix, not only the
    /// findings the assessment carries: a requirement the findings omit
    /// is absent, and an absent requirement is not a pass -- a recorded
    /// assessment with fewer verdicts than the matrix demands asserts
    /// nothing above what it carries whole. A level with a `NotMet` or a
    /// `NotEvaluated` underneath it is not asserted either, and verdicts
    /// that contradict each other refuse their requirement. An assessment
    /// whose evaluator version carries no known matrix asserts nothing.
    pub fn asserted_level(&self) -> Option<SlsaBuildLevel> {
        if !self.ladder_recognized() {
            return None;
        }
        [SlsaBuildLevel::L1, SlsaBuildLevel::L2, SlsaBuildLevel::L3]
            .into_iter()
            .filter(|level| self.unmet_at(*level).is_empty())
            .max()
    }

    /// The requirements of a level that do not hold: evaluated and
    /// refused, evaluated and left as a gap, **or missing from the
    /// findings altogether**. All three refuse the level -- a gap is not
    /// a pass and an absence is not a pass -- so the floor of a level
    /// sees the whole refusal, not only the explicit `No`s. A requirement
    /// whose carried verdicts contradict each other is reported with the
    /// refusing verdict. For an evaluator version this reader has no
    /// matrix for, the level profiles are empty -- the absence of
    /// refusals there is not an approval;
    /// [`SlsaAssessment::asserted_level`] asserts nothing for such an
    /// assessment.
    pub fn unmet_at(&self, level: SlsaBuildLevel) -> Vec<UnmetRequirement> {
        all_requirements()
            .into_iter()
            .filter(|requirement| {
                requirement
                    .minimum_level_in(&self.assessor_version)
                    .is_some_and(|minimum| minimum <= level)
            })
            .filter_map(|requirement| match self.carried_verdict(requirement) {
                None => Some(UnmetRequirement {
                    requirement,
                    verdict: None,
                }),
                Some(verdict) if verdict.is_met() => None,
                Some(verdict) => Some(UnmetRequirement {
                    requirement,
                    verdict: Some(verdict),
                }),
            })
            .collect()
    }

    /// The gaps: what this assessment could not evaluate and therefore
    /// does not assert past.
    pub fn gaps(&self) -> Vec<&SlsaFinding> {
        self.findings
            .iter()
            .filter(|finding| finding.status.gap().is_some())
            .collect()
    }

    /// Whether a level may be asserted; the reason is the whole finding
    /// list, which the caller can show.
    pub fn may_assert(&self, level: SlsaBuildLevel) -> bool {
        self.asserted_level()
            .is_some_and(|asserted| asserted >= level)
    }

    /// The citation the assessment makes of itself: the spec version, the
    /// evaluator version, and the normative requirements considered, each
    /// with the level it gates, its origin, and the verdict reached. The
    /// citation covers the **complete** matrix: a requirement the
    /// findings omit is cited as `NotEvaluated` with the absence named,
    /// never silently dropped, and contradicting verdicts are cited with
    /// the refusing one.
    pub fn evaluation_descriptor(&self) -> EvaluationDescriptor {
        EvaluationDescriptor {
            slsa_spec_version: SLSA_SPEC_VERSION.to_string(),
            evaluator_version: self.assessor_version.clone(),
            evaluator_is_current: self.evaluator_is_current(),
            normative_requirements: requirements_for_version(&self.assessor_version)
                .into_iter()
                .map(|requirement| {
                    let status = self.carried_verdict(requirement).unwrap_or_else(|| {
                        RequirementStatus::NotEvaluated {
                            gap: "the assessment carries no verdict for this requirement"
                                .to_string(),
                        }
                    });
                    NormativeRequirement {
                        requirement,
                        slsa_v12_requirement: requirement
                            .slsa_v12_requirement_in(&self.assessor_version)
                            .map(str::to_string),
                        minimum_level: requirement.minimum_level_in(&self.assessor_version),
                        is_hodei_extra: requirement.is_hodei_extra_in(&self.assessor_version),
                        status,
                    }
                })
                .collect(),
        }
    }
}

/// How far the chain went with the statement's bytes, which decides how
/// the statement's claims may be read.
///
/// - **Authenticated**: a key of the deployment said the bytes. The
///   statement's claims are evaluated as verdicts.
/// - **Unsigned**: nobody claimed authenticity -- the envelope carries no
///   signature at all. SLSA v1.2 requires none for L1, so the claims are
///   still evaluated, as identification and not as authentication.
/// - **Refused**: an authenticity claim exists and did not hold -- an
///   unknown key, a refused policy, unreadable bytes. A claim read from
///   material whose own authenticity failed is not a verdict: the
///   statement's subject and builder stay **unevaluated**, and the floor
///   of every level fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatementStanding {
    Authenticated,
    Unsigned,
    Refused,
}

fn statement_standing(chain: &ChainVerification) -> StatementStanding {
    if chain.cryptographic_holds {
        StatementStanding::Authenticated
    } else if matches!(
        &chain.attestation.verification,
        AttestationVerification::Unverified {
            reason: SignatureFailure::NoSignature
        }
    ) {
        StatementStanding::Unsigned
    } else {
        StatementStanding::Refused
    }
}

/// Evaluates the provenance behind a chain verification against the
/// expectations, given the identity the chain was asked to confirm.
///
/// The subject and the signature are not re-verified here -- the chain
/// ran them once -- but they are read apart: the **bytes** may verify
/// (`cryptographic_holds`) while the **statement** speaks about a
/// different artifact, and the ladder turns on the second fact too. What
/// the assessor adds is the ladder over those verdicts and over the
/// build identity, and it is exact about what it could not judge.
pub fn assess_provenance(
    chain: &ChainVerification,
    expected: &ExpectedIdentity,
    expectations: &SlsaExpectations,
) -> SlsaAssessment {
    let attestation = &chain.attestation;
    let standing = statement_standing(chain);
    let mut findings = Vec::new();

    // ProvenanceAvailable: the envelope carried a readable SLSA v1
    // statement. The existence of the JSON file is not the test -- the
    // predicate type, the statement type and a non-empty subject are.
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::ProvenanceAvailable,
        status: if attestation.statement.predicate_type == SLSA_PROVENANCE_PREDICATE_TYPE
            && !attestation.statement.subject.is_empty()
        {
            RequirementStatus::Met
        } else {
            RequirementStatus::NotMet {
                reason: format!(
                    "the predicate type is {:?} and the subject list has {} entries",
                    attestation.statement.predicate_type,
                    attestation.statement.subject.len()
                ),
            }
        },
    });

    // ProvenanceSigned: the verdict of the bytes, kept apart from what
    // the policy did later. The signature is the L2 requirement of
    // authenticity: it is evaluated here at every assessment, and it
    // gates no level below L2.
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::ProvenanceSigned,
        status: if chain.cryptographic_holds {
            RequirementStatus::Met
        } else {
            RequirementStatus::NotMet {
                reason: attestation.verification.to_string(),
            }
        },
    });

    // SubjectVerified: the statement names the artifact the verification
    // was offered for. The expectation applies at every level, so a
    // wrong-digest bundle fails the floor. When the chain refused the
    // material's own authenticity, the statement's subject claim was
    // never evaluated and stays a gap -- never a pass.
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::SubjectVerified,
        status: match standing {
            StatementStanding::Refused => RequirementStatus::NotEvaluated {
                gap: format!(
                    "the chain refused before the subject could be verified: {}",
                    attestation.verification
                ),
            },
            _ if attestation.speaks_about(&expected.subject_algorithm, &expected.subject_digest) => {
                RequirementStatus::Met
            }
            _ => RequirementStatus::NotMet {
                reason: format!(
                    "the statement does not name {}:{}",
                    expected.subject_algorithm, expected.subject_digest
                ),
            },
        },
    });

    // BuilderTrusted: the trusted-builder policy is data, and this is
    // where it is read. The expectation applies at every level, and an
    // empty list is an untrusted list. When the chain refused the
    // material's own authenticity, the builder claim was never evaluated.
    let builder = attestation.statement.predicate.builder_id.as_str();
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::BuilderTrusted,
        status: match standing {
            StatementStanding::Refused => RequirementStatus::NotEvaluated {
                gap: format!(
                    "the chain refused before the builder could be verified: {}",
                    attestation.verification
                ),
            },
            _ if builder.is_empty() => RequirementStatus::NotMet {
                reason: "the provenance names no builder".to_string(),
            },
            _ if expectations
                .trusted_builder_ids
                .iter()
                .any(|trusted| trusted == builder) =>
            {
                RequirementStatus::Met
            }
            _ => RequirementStatus::NotMet {
                reason: format!("the builder {builder} is not in the trusted builder list"),
            },
        },
    });

    // IssuerPinned: Hodei's extra over the standard, and the way it
    // evaluates the hosted platform's identity for L2. The chain enforced
    // the pin when it was asked to, and it reached the issuer check only
    // after the signature and the subject held. A chain that verified
    // without an issuer expectation proves nothing about the platform,
    // and a chain that refused BEFORE the issuer check (a bad signature,
    // a revoked root, the wrong subject) never tested the pin at all.
    // Both are `NotEvaluated`, not `Met` and not a false `NotMet`: the
    // assessor separates "the pin failed" from "the pin was never
    // reached".
    let pin_reached_and_held = matches!(attestation.verification, AttestationVerification::Verified { .. })
        // The builder mismatch is recorded last and does not stop the
        // issuer check, so a chain refused for the builder still proved
        // the issuer pin.
        || matches!(
            &attestation.verification,
            AttestationVerification::Invalid {
                reason: SignatureFailure::IdentityMismatch { expected, .. }
            } if expected != expectations.pinned_issuer.as_deref().unwrap_or_default()
        );
    let pin_failed = matches!(
        &attestation.verification,
        AttestationVerification::Invalid {
            reason: SignatureFailure::IdentityMismatch { expected, .. }
        } if Some(expected.as_str()) == expectations.pinned_issuer.as_deref()
    );
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::IssuerPinned,
        status: match &expectations.pinned_issuer {
            None => RequirementStatus::NotEvaluated {
                gap: "the deployment pins no issuer, so the hosted build platform's identity cannot be evaluated and L2 cannot be met".to_string(),
            },
            Some(pinned) if expected.issuer.is_none() => RequirementStatus::NotEvaluated {
                gap: format!(
                    "the chain was run without an issuer pin to {pinned}, so the platform's identity was not verified"
                ),
            },
            // The policy's pin and the chain's pin are two independent
            // inputs. When they diverge, the chain never tested the
            // policy's pin -- whatever it decided was about another
            // issuer -- so the requirement stays unevaluated.
            Some(pinned) if expected.issuer.as_deref() != Some(pinned.as_str()) => {
                RequirementStatus::NotEvaluated {
                    gap: format!(
                        "the chain was run pinned to {}, not to the policy's {pinned}: the policy's pin was never tested",
                        expected.issuer.as_deref().unwrap_or("<none>"),
                    ),
                }
            }
            _ if pin_reached_and_held => RequirementStatus::Met,
            _ if pin_failed => RequirementStatus::NotMet {
                reason: format!(
                    "the signing root is not pinned to {}: {}",
                    expectations.pinned_issuer.as_deref().unwrap_or_default(),
                    attestation.verification
                ),
            },
            Some(pinned) => RequirementStatus::NotEvaluated {
                gap: format!(
                    "the chain refused before the issuer pin to {pinned} could be tested: {}",
                    attestation.verification
                ),
            },
        },
    });

    // NonFalsifiable: what the signature and the pinned root cannot say
    // alone. The platform guarantee rests on the deployment's explicit
    // establishment (`builder_identity_proven`), never on a signature or
    // on the statement's words.
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::NonFalsifiable,
        status: if expectations.builder_identity_proven
            && chain.cryptographic_holds
            && chain.root_key.is_some()
        {
            RequirementStatus::Met
        } else {
            RequirementStatus::NotEvaluated {
                gap: "provenance unforgeable: that the builder platform's own identity signed cannot be established from provenance alone; the deployment must establish it".to_string(),
            }
        },
    });

    // IsolatedPlatform: the SLSA v1.2 `isolated_platform` requirement,
    // evaluated only through the deployment's specific isolation
    // establishment (`isolated_platform_established`). Complete
    // declared inputs sustain nothing of it: knowing what entered a
    // build does not show that concurrent builds cannot influence each
    // other, that a build cannot reach platform secrets, that nothing
    // persists into the next build's environment, or that the cache
    // cannot be poisoned across builds. Without that evaluation the
    // requirement stays `NotEvaluated`, however complete the inputs.
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::IsolatedPlatform,
        status: if expectations.isolated_platform_established {
            RequirementStatus::Met
        } else {
            RequirementStatus::NotEvaluated {
                gap: "isolated_platform: the deployment has not established that the build platform is isolated (build-to-build isolation, protection of platform secrets, ephemeral environments and cache controls); complete declared inputs alone do not prove isolation".to_string(),
            }
        },
    });

    // HermeticBuild: Hodei's own extra over the standard, evaluated
    // apart from `isolated_platform`. SLSA v1.2 requires hermeticity
    // at no level; Hodei additionally requires for L3 that the declared
    // inputs be complete -- every resolved dependency digested, and
    // the deployment establishing (`hermetic_declared_complete`) that
    // nothing was left undeclared. An isolated platform that is not
    // hermetic meets IsolatedPlatform above and fails only here.
    let declared_with_digests = attestation
        .statement
        .predicate
        .resolved_dependencies
        .iter()
        .all(|dependency| {
            !dependency.digests.is_empty()
                && dependency.digests.values().all(|digest| !digest.is_empty())
        });
    findings.push(SlsaFinding {
        requirement: SlsaRequirement::HermeticBuild,
        status: if !declared_with_digests {
            RequirementStatus::NotMet {
                reason: "a resolved dependency is declared without a digest: the declared inputs are not completely declared".to_string(),
            }
        } else if expectations.hermetic_declared_complete {
            RequirementStatus::Met
        } else {
            RequirementStatus::NotEvaluated {
                gap: "hermetic completeness: that the declared inputs are the whole input set cannot be read from the JSON; the deployment must establish that nothing was left undeclared. This is distinct from isolated_platform, which complete inputs do not satisfy either".to_string(),
            }
        },
    });

    SlsaAssessment {
        assessor_version: SLSA_ASSESSMENT_VERSION.to_string(),
        findings,
    }
}
