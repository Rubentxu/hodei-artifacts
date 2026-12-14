//! The freshness of a delivered investigation.
//!
//! A report says what it read, and says it with its manifest: the seals of
//! what it read and the version of the world in which it read it. That report is an
//! assertion with a date, and the question is whether it is still true.
//!
//! The answer has THREE values, not two: `Current`, `Stale` and `Unknown`.
//! A report may still be current, may have expired, and there may be
//! no way to know. The third is NOT the first: a store that does not
//! answer does not say that the world did not move, it says that nobody knows. A
//! checker that answered "current" when in doubt would fabricate a
//! guarantee it does not have.
//!
//! # What expires and what does not
//!
//! What the report **supports** expires: the support of the relation it
//! read, and the evidence with the digest it read. What happened in
//! the world and the report did not read does NOT expire: a new relation of another subject does not
//! invalidate a report that did not mention it, and a support that was added to
//! a relation the report read still leaves standing what the
//! report said about it.
//!
//! # Where the decision is
//!
//! There is a PURE function here and nothing else: `judge` compares a manifest
//! with a world and states a verdict. The world (the current versions,
//! the current digests, the current changes) is brought by
//! storage, and storage does not decide: this function decides.
//! That is why the same manifest and the same world give the same verdict,
//! always.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::read_set::{ReadKind, ReadSet};

/// The source the graph comes from: the version that the manifest says
/// it read.
pub const GRAPH_SOURCE: &str = "graph";

/// The source the evidence comes from: the digests that the manifest
/// says it read.
pub const EVIDENCE_SOURCE: &str = "evidence";

/// The source the trust evaluation comes from: the specification, the
/// evaluator and the signing roots a conclusion was made under. It is a
/// SOURCE like the graph is: it has a version (a stable digest of its
/// canonical form), it can move, and what a conclusion declared of it is
/// checked against what the deployment runs NOW.
pub const EVALUATION_SOURCE: &str = "slsa_evaluation";

/// Reserved manifest marker: at least one delivered content read could not be
/// established. Its numeric value is not a source version. A fresh retrieval
/// is required; even a matching world generation cannot make it current.
pub const INCOMPLETE_CONTENT_SOURCE: &str = "incomplete_evidence_content";

/// What happened to a reference of the world.
///
/// The name in the served contract distinguishes itself from the other
/// change kind of the same document, the one of the freeze comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = InvestigationChangeKind)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// The reference was added.
    Added,
    /// The reference was withdrawn: what supported it is no longer there.
    Removed,
    /// The reference is no longer there: there is nothing where what was read was.
    Gone,
    /// The reference changed: what supported it is no longer the same.
    Changed,
}

/// A reference of the world that moved.
///
/// It carries **the support that moved**, because the relation identity is not
/// enough: a relation may have several supports, and what stops being
/// supported is ONE support, not the whole relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ChangedReference {
    /// The source that moved.
    pub source: String,
    /// What kind of reference it is.
    pub kind: ReadKind,
    /// The identity of the reference.
    pub resource: String,
    /// The support that moved: the evidence that supported it.
    pub evidence: String,
    /// What happened to it.
    pub what: ChangeKind,
}

/// The current world, stated as what storage was able to answer.
///
/// What is not here is what could not be queried: a source that
/// does not answer is stated with `unreachable`, and what is stated with
/// `unreachable` is NOT counted as "the same as before".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CurrentWorld {
    /// The generation of each source now.
    pub generations: Vec<(String, u64)>,
    /// The current digest of each piece of evidence.
    pub digests: Vec<(String, String)>,
    /// What moved since the generation that the manifest says it
    /// read.
    pub changes: Vec<ChangedReference>,
    /// The sources that could not be queried.
    pub unreachable: Vec<String>,
}

impl CurrentWorld {
    /// The world of a source that could not be queried.
    pub fn unreachable(source: impl Into<String>) -> Self {
        Self {
            unreachable: vec![source.into()],
            ..Self::default()
        }
    }
}

/// Whether a delivered investigation still rests on the world.
///
/// `Stale` says **what** changed, because a report that expires without saying
/// why is not actionable: whoever asked for it must know what to re-read.
/// a leer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    /// The world did not move under what the report says.
    Current,
    /// The world moved, and what moved touches what the report
    /// supports.
    Stale {
        /// The references that changed.
        changed: Vec<ChangedReference>,
    },
    /// It could not be known: a source could not be queried.
    Unknown {
        /// Why it could not be known.
        reason: String,
    },
}

impl Freshness {
    /// Whether the report is still current.
    pub fn is_current(&self) -> bool {
        matches!(self, Self::Current)
    }

    /// Whether the report expired.
    pub fn is_stale(&self) -> bool {
        matches!(self, Self::Stale { .. })
    }

    /// Whether it could not be known.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown { .. })
    }
}

/// Says whether the investigation that the manifest supports is still current.
///
/// It is a **pure** function: the same manifest and the same world give the
/// same verdict, always. And the verdict has three values: what is known
/// to have expired, what is known to be still current, and what is not known.
///
/// A proven `Stale` beats an `Unknown`: if it is known that the world
/// moved under the report, the report is obsolete, and that the rest
/// cannot additionally be checked does not save it.
pub fn judge(report: &ReadSet, world: &CurrentWorld) -> Freshness {
    let mut changed: Vec<ChangedReference> = Vec::new();
    let mut unknown: Option<String> = None;

    // A manifest that does not say which world it spoke of cannot be checked.
    if report.generations.is_empty() {
        unknown = Some("the report does not say which version of the world it read".to_string());
    }

    // The manifest's sources: each says in which version it was read, and
    // each is contrasted with the current version.
    for (source, expected) in &report.generations {
        if source == INCOMPLETE_CONTENT_SOURCE {
            unknown.get_or_insert_with(|| {
                "content was not available during the original read".to_string()
            });
            continue;
        }
        if world
            .unreachable
            .iter()
            .any(|unreachable| unreachable == source)
        {
            unknown.get_or_insert_with(|| format!("the source {source} could not be consulted"));
            continue;
        }
        let Some((_, current)) = world.generations.iter().find(|(name, _)| name == source) else {
            unknown.get_or_insert_with(|| format!("the source {source} could not be consulted"));
            continue;
        };
        if current == expected {
            // The source did not move: what was read is still what
            // is there.
            continue;
        }
        // The source moved. What moved may have nothing to do
        // with what the report says: what the report did NOT read cannot
        // expire what it did read.
        for change in world
            .changes
            .iter()
            .filter(|change| &change.source == source)
        {
            let rests_on_it = report.stamps.iter().any(|stamp| {
                stamp.kind == change.kind
                    && stamp.resource == change.resource
                    && stamp.verified_by == change.evidence
            });
            if rests_on_it && !changed.contains(change) {
                changed.push(change.clone());
            }
        }
    }

    // The evidence: the current digest must be the one from back then. What
    // is no longer there can no longer be read, and a report that rests on something
    // that is not there is obsolete.
    let evidence_stamps: Vec<_> = report
        .stamps
        .iter()
        .filter(|stamp| stamp.kind == ReadKind::Evidence)
        .collect();
    if !evidence_stamps.is_empty() {
        if world
            .unreachable
            .iter()
            .any(|unreachable| unreachable == EVIDENCE_SOURCE)
        {
            unknown.get_or_insert_with(|| {
                format!("the source {EVIDENCE_SOURCE} could not be consulted")
            });
        } else {
            for stamp in evidence_stamps {
                let moved = match world.digests.iter().find(|(id, _)| *id == stamp.resource) {
                    Some((_, digest)) if *digest == stamp.verified_by => None,
                    Some(_) => Some(ChangeKind::Changed),
                    None => Some(ChangeKind::Gone),
                };
                if let Some(what) = moved {
                    let reference = ChangedReference {
                        source: EVIDENCE_SOURCE.to_string(),
                        kind: ReadKind::Evidence,
                        resource: stamp.resource.clone(),
                        evidence: stamp.resource.clone(),
                        what,
                    };
                    if !changed.contains(&reference) {
                        changed.push(reference);
                    }
                }
            }
        }
    }

    if !changed.is_empty() {
        Freshness::Stale { changed }
    } else if let Some(reason) = unknown {
        Freshness::Unknown { reason }
    } else {
        Freshness::Current
    }
}

/// The trust evaluation a conclusion was made under, as the evaluator
/// publishes it: the version of the specification its matrix implements,
/// the version of the evaluator that produced the verdicts, and the
/// signing roots the verdicts were pinned to, each with the digest of
/// its key.
///
/// It is the DEPENDENCY, said once, that selective reevaluation folds
/// into the mechanisms that already exist: it goes into the read-set as
/// policy stamps (the manifest is the analysis key's input, so a change
/// here changes the key), and into the freshness check as the current
/// side of [`judge_with_evaluation`]. It replaces nothing: the same
/// stamps, the same generations and the same judge answer as before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EvaluationStamp {
    /// The specification version the evaluation's matrix implements.
    pub slsa_spec_version: String,
    /// The version of the evaluator that produced the verdicts.
    pub evaluator_version: String,
    /// The signing roots the evaluation was pinned to, as
    /// `(root id, key digest)`, kept in a stable order.
    pub trust_roots: Vec<(String, String)>,
}

/// The manifest resource that states which specification version a
/// conclusion was made under.
pub const EVALUATION_SPEC_RESOURCE: &str = "slsa/spec";

/// The manifest resource that states which evaluator version a
/// conclusion was made under.
pub const EVALUATION_EVALUATOR_RESOURCE: &str = "slsa/evaluator";

/// The manifest resource that states which signing root a conclusion
/// was pinned to, completed with the root's identity.
pub fn evaluation_root_resource(root_id: &str) -> String {
    format!("slsa/root/{root_id}")
}

impl EvaluationStamp {
    /// The stamp of an evaluation made under a specification and an
    /// evaluator, with no roots pinned yet.
    pub fn new(slsa_spec_version: impl Into<String>, evaluator_version: impl Into<String>) -> Self {
        Self {
            slsa_spec_version: slsa_spec_version.into(),
            evaluator_version: evaluator_version.into(),
            trust_roots: Vec::new(),
        }
    }

    /// Pins one signing root, keeping the roots in a stable order.
    pub fn with_root(mut self, root_id: impl Into<String>, key_digest: impl Into<String>) -> Self {
        self.trust_roots.push((root_id.into(), key_digest.into()));
        self.trust_roots.sort();
        self
    }

    /// The canonical form: one stable line without clocks or accidental
    /// order. Two evaluations of the same world give the same text, and
    /// this text is what the analysis key's input carries.
    pub fn canonical(&self) -> String {
        let roots = self
            .trust_roots
            .iter()
            .map(|(id, digest)| format!("{id}:{digest}"))
            .collect::<Vec<_>>()
            .join(";");
        format!(
            "spec={}|evaluator={}|roots={roots}",
            self.slsa_spec_version, self.evaluator_version
        )
    }

    /// The version of the evaluation source: a stable digest of the
    /// canonical form, so the source takes its place in the same
    /// generations vector the graph and the evidence already use.
    pub fn generation_value(&self) -> u64 {
        generation_digest(self.canonical().as_bytes())
    }

    /// What moved from `previous` to `self`, said as the references of
    /// the evaluation source: one reference per dependency that changed,
    /// never a wholesale "everything expired". A root the conclusion
    /// never pinned is not a change for it: what it did not declare
    /// cannot expire what it said.
    pub fn changes_from(&self, previous: &EvaluationStamp) -> Vec<ChangedReference> {
        let mut changes = Vec::new();
        if self.slsa_spec_version != previous.slsa_spec_version {
            changes.push(ChangedReference {
                source: EVALUATION_SOURCE.to_string(),
                kind: ReadKind::Policy,
                resource: EVALUATION_SPEC_RESOURCE.to_string(),
                evidence: previous.slsa_spec_version.clone(),
                what: ChangeKind::Changed,
            });
        }
        if self.evaluator_version != previous.evaluator_version {
            changes.push(ChangedReference {
                source: EVALUATION_SOURCE.to_string(),
                kind: ReadKind::Policy,
                resource: EVALUATION_EVALUATOR_RESOURCE.to_string(),
                evidence: previous.evaluator_version.clone(),
                what: ChangeKind::Changed,
            });
        }
        for (root_id, previous_digest) in &previous.trust_roots {
            match self.trust_roots.iter().find(|(id, _)| id == root_id) {
                Some((_, current_digest)) if current_digest == previous_digest => continue,
                Some(_) => changes.push(ChangedReference {
                    source: EVALUATION_SOURCE.to_string(),
                    kind: ReadKind::Policy,
                    resource: evaluation_root_resource(root_id),
                    evidence: previous_digest.clone(),
                    what: ChangeKind::Changed,
                }),
                None => changes.push(ChangedReference {
                    source: EVALUATION_SOURCE.to_string(),
                    kind: ReadKind::Policy,
                    resource: evaluation_root_resource(root_id),
                    evidence: previous_digest.clone(),
                    what: ChangeKind::Gone,
                }),
            }
        }
        changes
    }
}

/// The current world EXTENDED with the trust evaluation the deployment
/// runs. It composes, it does not replace: [`CurrentWorld`] is the world
/// storage already answers with, and the evaluation is what the
/// evaluator publishes about the configuration of now.
pub struct EvaluationWorld {
    /// The world of the graph and the evidence, as always.
    pub world: CurrentWorld,
    /// The evaluation now configured. `None` says it could not be
    /// consulted: a conclusion that declared the dependency is NOT kept
    /// as current on a world that cannot answer.
    pub evaluation: Option<EvaluationStamp>,
}

impl EvaluationWorld {
    /// The world of an evaluation the deployment could not consult.
    pub fn evaluation_unreachable(world: CurrentWorld) -> Self {
        Self {
            world,
            evaluation: None,
        }
    }
}

/// Whether the report DECLARES the trust evaluation as a dependency: it
/// does when its manifest carries any of the evaluation stamps. A
/// conclusion that never declared it is not asked about it -- the
/// change of a source foreign to the result does not invalidate it.
fn declares_evaluation(report: &ReadSet) -> bool {
    report.stamps.iter().any(|stamp| {
        stamp.kind == ReadKind::Policy
            && (stamp.resource == EVALUATION_SPEC_RESOURCE
                || stamp.resource == EVALUATION_EVALUATOR_RESOURCE
                || stamp.resource.starts_with("slsa/root/"))
    })
}

/// Says whether the investigation is still current, over the world AND
/// over the trust evaluation the deployment runs now.
///
/// It FOLDS the evaluation dependency onto [`judge`], which stays the
/// one answer for the graph and the evidence: the same manifest and the
/// same world give the same verdict, always. The precedence is the
/// judge's own, plus one rule: a proven `Stale` beats an `Unknown`, and
/// an `Unknown` beats a `Current` that nobody could check.
///
/// Only what the report DECLARED is checked: a report without
/// evaluation stamps is neither expired nor held back by the evaluation
/// source, exactly as a relation it never read cannot expire it.
pub fn judge_with_evaluation(report: &ReadSet, world: &EvaluationWorld) -> Freshness {
    // The evaluation the caller brought IS the current side of the
    // source: the world answers about it with the same generations
    // vector the graph and the evidence use, so a declared generation
    // is checkable without a second channel.
    let mut world_view = world.world.clone();
    if let Some(now) = world.evaluation.as_ref()
        && !world_view
            .generations
            .iter()
            .any(|(source, _)| source == EVALUATION_SOURCE)
    {
        world_view.generations.push((
            EVALUATION_SOURCE.to_string(),
            now.generation_value(),
        ));
    }
    let base = judge(report, &world_view);
    if !declares_evaluation(report) {
        return base;
    }
    let Some(now) = world.evaluation.as_ref() else {
        return match base {
            Freshness::Stale { .. } => base,
            Freshness::Unknown { reason } => Freshness::Unknown { reason },
            Freshness::Current => Freshness::Unknown {
                reason: format!("the source {EVALUATION_SOURCE} could not be consulted"),
            },
        };
    };

    // The declared dependencies, read back from the manifest: what the
    // report said it was made under.
    let declared_spec = declared_value(report, EVALUATION_SPEC_RESOURCE);
    let declared_evaluator = declared_value(report, EVALUATION_EVALUATOR_RESOURCE);
    let mut changed: Vec<ChangedReference> = Vec::new();
    if let Some(spec) = declared_spec
        && spec != now.slsa_spec_version
    {
        changed.push(ChangedReference {
            source: EVALUATION_SOURCE.to_string(),
            kind: ReadKind::Policy,
            resource: EVALUATION_SPEC_RESOURCE.to_string(),
            evidence: spec,
            what: ChangeKind::Changed,
        });
    }
    if let Some(evaluator) = declared_evaluator
        && evaluator != now.evaluator_version
    {
        changed.push(ChangedReference {
            source: EVALUATION_SOURCE.to_string(),
            kind: ReadKind::Policy,
            resource: EVALUATION_EVALUATOR_RESOURCE.to_string(),
            evidence: evaluator,
            what: ChangeKind::Changed,
        });
    }
    for stamp in report
        .stamps
        .iter()
        .filter(|stamp| stamp.kind == ReadKind::Policy && stamp.resource.starts_with("slsa/root/"))
    {
        let root_id = stamp.resource.trim_start_matches("slsa/root/");
        let moved = match now
            .trust_roots
            .iter()
            .find(|(id, _)| id == root_id)
        {
            Some((_, digest)) if *digest == stamp.verified_by => None,
            Some(_) => Some(ChangeKind::Changed),
            None => Some(ChangeKind::Gone),
        };
        if let Some(what) = moved
            && !changed.iter().any(|change| change.resource == stamp.resource)
        {
            changed.push(ChangedReference {
                source: EVALUATION_SOURCE.to_string(),
                kind: ReadKind::Policy,
                resource: stamp.resource.clone(),
                evidence: stamp.verified_by.clone(),
                what,
            });
        }
    }

    if !changed.is_empty() {
        return match base {
            Freshness::Stale { changed: mut base_changed } => {
                base_changed.extend(changed);
                Freshness::Stale {
                    changed: base_changed,
                }
            }
            _ => Freshness::Stale { changed },
        };
    }
    base
}

/// The value a manifest declares for one evaluation dependency, when it
/// declares it.
fn declared_value(report: &ReadSet, resource: &str) -> Option<String> {
    report
        .stamps
        .iter()
        .find(|stamp| stamp.kind == ReadKind::Policy && stamp.resource == resource)
        .map(|stamp| stamp.verified_by.clone())
}

/// Why a conclusion leaves the state it was served in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReevalReason {
    /// The trust evaluation moved under it: which dependency, and what
    /// it said before.
    EvaluationChanged { what: String, previous: String },
    /// A relation it read moved.
    RelationChanged { relation: String },
    /// The content of a piece of evidence it rests on moved.
    ContentChanged { evidence: String },
}

/// What the selective plan does with ONE conclusion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReevalDecision {
    /// It still rests on the world: the analysis it cost is REUSED, and
    /// nothing runs again.
    Reuse,
    /// The world moved under what it declared: it is reevaluated, and
    /// the reason says what moved.
    Reevaluate { reason: ReevalReason },
    /// It cannot be kept current and the world cannot say why: it goes
    /// to the queue of fresh retrievals. Uncertain data and an
    /// unreadable cursor never conserve a conclusion as current.
    QueueFreshRetrieval { reason: String },
}

/// One line of the selective plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReevalPlanEntry {
    /// The conclusion the line is about, named by whoever plans.
    pub conclusion: String,
    /// What happens to it.
    pub decision: ReevalDecision,
}

/// The selective plan over a batch of conclusions: which are REUSED and
/// which are reevaluated, with the reason of each and the queue of the
/// ones that cannot be checked. It is [`judge_with_evaluation`] said in
/// plural, with the counters the reuse measurement needs.
///
/// The **avoided time is an ESTIMATE**, stated as such: it is the
/// configured cost estimate of one analysis times the conclusions
/// reused, and it is never a measurement. The **measured time** is the
/// caller's to fill: whoever executes the plan records around the work
/// it actually ran.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReevalPlan {
    /// Conclusions whose analysis is reused.
    pub reused: usize,
    /// Conclusions that are reevaluated.
    pub reevaluated: usize,
    /// Conclusions in the queue of fresh retrievals: uncertain, not stale.
    pub queued: usize,
    /// One line per conclusion.
    pub entries: Vec<ReevalPlanEntry>,
    /// The ESTIMATED time the reuse saved, in milliseconds. An estimate,
    /// never a measurement.
    pub estimated_avoided_ms: u64,
    /// The MEASURED time of the reevaluation the caller executed, in
    /// milliseconds, when it was measured.
    pub measured_ms: Option<u64>,
}

impl ReevalPlan {
    /// Records the measured duration of the executed reevaluation.
    pub fn measured(&mut self, millis: u64) {
        self.measured_ms = Some(millis);
    }

    /// How many conclusions wait in the queue of fresh retrievals.
    pub fn queue_depth(&self) -> usize {
        self.queued
    }
}

/// Plans the selective reevaluation of a batch of conclusions against
/// one world. Each conclusion brings its name and the manifest it was
/// delivered with; the plan says reuse, reevaluate (with the reason) or
/// queue for a fresh retrieval, and carries the counters.
pub fn plan_reeval<'a>(
    conclusions: impl IntoIterator<Item = (&'a str, &'a ReadSet)>,
    world: &EvaluationWorld,
    cost_estimate_ms: u64,
) -> ReevalPlan {
    let mut plan = ReevalPlan::default();
    for (name, report) in conclusions {
        let decision = match judge_with_evaluation(report, world) {
            Freshness::Current => ReevalDecision::Reuse,
            Freshness::Unknown { reason } => ReevalDecision::QueueFreshRetrieval { reason },
            Freshness::Stale { changed } => ReevalDecision::Reevaluate {
                reason: reason_of(&changed),
            },
        };
        match &decision {
            ReevalDecision::Reuse => {
                plan.reused += 1;
                plan.estimated_avoided_ms += cost_estimate_ms;
            }
            ReevalDecision::Reevaluate { .. } => plan.reevaluated += 1,
            ReevalDecision::QueueFreshRetrieval { .. } => plan.queued += 1,
        }
        plan.entries.push(ReevalPlanEntry {
            conclusion: name.to_string(),
            decision,
        });
    }
    plan
}

/// The reason of a staleness, said from the reference that moved first:
/// the evaluation source is an evaluation reason, a relation stamp is a
/// relation reason, and the evidence digest is a content reason.
fn reason_of(changed: &[ChangedReference]) -> ReevalReason {
    let first = changed
        .first()
        .expect("a stale verdict says which reference moved");
    match (first.source.as_str(), first.kind) {
        (EVALUATION_SOURCE, _) => ReevalReason::EvaluationChanged {
            what: first.resource.clone(),
            previous: first.evidence.clone(),
        },
        (_, ReadKind::Relation) => ReevalReason::RelationChanged {
            relation: first.resource.clone(),
        },
        _ => ReevalReason::ContentChanged {
            evidence: first.evidence.clone(),
        },
    }
}

/// A stable 64-bit generation of the evaluation's canonical form: the
/// same digest the content uses, cut to the generation's width.
fn generation_digest(bytes: &[u8]) -> u64 {
    let digest = hodei_evidence::ContentDigest::of_bytes(bytes);
    let mut cut = [0u8; 8];
    let hex = digest.value.as_bytes();
    cut.copy_from_slice(&hex[..8]);
    u64::from_be_bytes(cut)
}

#[cfg(test)]
mod evaluation_tests {
    use super::*;
    use crate::read_set::{ReadSet, ReadStamp, TrustEvaluationDeclaration};

    /// The evaluation the deployment runs NOW: spec v1.2, evaluator v2,
    /// one signing root.
    fn the_evaluation() -> EvaluationStamp {
        EvaluationStamp::new("v1.2", "assessor/2")
            .with_root("signing-root", "sha256:root-key-digest")
    }

    /// A world whose graph and evidence did not move.
    fn the_still_world() -> CurrentWorld {
        CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), 12)],
            digests: vec![("ev-1".to_string(), "sha256:aaa".to_string())],
            changes: Vec::new(),
            unreachable: Vec::new(),
        }
    }

    /// A content analysis that DECLARES the evaluation it was made
    /// under, over evidence ev-1 and one relation.
    fn the_declaring_report() -> ReadSet {
        let mut report = ReadSet::empty();
        report.generation(GRAPH_SOURCE, 12);
        report.read(ReadStamp::relation("contains|a|b", "ev-1"));
        report.read(ReadStamp::evidence("ev-1", "sha256:aaa"));
        report.declare_trust_evaluation(&the_evaluation());
        report
    }

    /// The same content analysis WITHOUT the evaluation dependency: it
    /// never declared it, so the evaluation source is foreign to it.
    fn the_content_only_report() -> ReadSet {
        let mut report = ReadSet::empty();
        report.generation(GRAPH_SOURCE, 12);
        report.read(ReadStamp::relation("contains|a|b", "ev-1"));
        report.read(ReadStamp::evidence("ev-1", "sha256:aaa"));
        report
    }

    /// A conclusion that declared the evaluation, whose world did not
    /// move and whose evaluation is the current one, REMAINS CURRENT.
    #[test]
    fn a_declared_evaluation_that_is_still_the_current_one_is_current() {
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(the_evaluation()),
        };
        assert_eq!(
            judge_with_evaluation(&the_declaring_report(), &world),
            Freshness::Current
        );
    }

    /// The evaluator version moved: the conclusions that declared it go
    /// STALE, and the reason names WHICH dependency and what it said.
    /// This is the versioned evaluation change of the evaluator, said
    /// through the same verdict the graph and the evidence already use.
    #[test]
    fn an_evaluator_version_change_makes_only_the_declaring_conclusions_stale() {
        let moved = EvaluationStamp::new("v1.2", "assessor/3")
            .with_root("signing-root", "sha256:root-key-digest");
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(moved),
        };

        // The declaring conclusion expires, saying why.
        match judge_with_evaluation(&the_declaring_report(), &world) {
            Freshness::Stale { changed } => {
                assert_eq!(changed.len(), 1, "una dependencia cambio: {changed:?}");
                assert_eq!(changed[0].source, EVALUATION_SOURCE);
                assert_eq!(changed[0].resource, EVALUATION_EVALUATOR_RESOURCE);
                assert_eq!(changed[0].what, ChangeKind::Changed);
            }
            other => panic!("el cambio de evaluador expira lo declarado: {other:?}"),
        }
        // The content-only conclusion does NOT: the evaluation source is
        // foreign to what it declared.
        assert_eq!(
            judge_with_evaluation(&the_content_only_report(), &world),
            Freshness::Current
        );
    }

    /// A signing root moved its key and another was withdrawn: only the
    /// conclusions that pinned THOSE roots expire, root by root, and an
    /// ADDED root invalidates nobody (what was not declared cannot
    /// expire what was said).
    #[test]
    fn root_changes_are_selective_per_declared_root() {
        let moved = EvaluationStamp::new("v1.2", "assessor/2")
            .with_root("signing-root", "sha256:new-key")
            .with_root("added-root", "sha256:new-root");
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(moved),
        };
        match judge_with_evaluation(&the_declaring_report(), &world) {
            Freshness::Stale { changed } => {
                assert_eq!(changed.len(), 1, "solo la raiz declarada movio: {changed:?}");
                assert_eq!(
                    changed[0].resource,
                    crate::freshness::evaluation_root_resource("signing-root")
                );
                assert_eq!(changed[0].what, ChangeKind::Changed);
            }
            other => panic!("el cambio de raiz expira lo que la declaro: {other:?}"),
        }

        // A root the world no longer has: GONE, not changed.
        let without = EvaluationStamp::new("v1.2", "assessor/2");
        let world_without = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(without),
        };
        match judge_with_evaluation(&the_declaring_report(), &world_without) {
            Freshness::Stale { changed } => {
                assert_eq!(changed[0].what, ChangeKind::Gone);
            }
            other => panic!("una raiz retirada expira su conclusion: {other:?}"),
        }
    }

    /// The specification version moved under a conclusion: it expires
    /// with the spec named, together with whatever else moved.
    #[test]
    fn a_spec_version_change_is_said_as_such() {
        let moved = EvaluationStamp::new("v1.3", "assessor/3")
            .with_root("signing-root", "sha256:root-key-digest");
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(moved),
        };
        match judge_with_evaluation(&the_declaring_report(), &world) {
            Freshness::Stale { changed } => {
                assert_eq!(changed.len(), 2, "spec y evaluador: {changed:?}");
                assert!(changed
                    .iter()
                    .any(|change| change.resource == EVALUATION_SPEC_RESOURCE));
            }
            other => panic!("el cambio de especificacion expira: {other:?}"),
        }
    }

    /// A world that cannot say which evaluation it runs does NOT keep a
    /// declaring conclusion as current: it says it is unknown. And a
    /// PROVEN staleness still beats the unknown.
    #[test]
    fn an_evaluation_the_world_cannot_answer_does_not_say_current() {
        let world = EvaluationWorld::evaluation_unreachable(the_still_world());
        assert!(matches!(
            judge_with_evaluation(&the_declaring_report(), &world),
            Freshness::Unknown { .. }
        ));
        // The content-only conclusion is untouched by what it never
        // declared: it stays current over a still world.
        assert_eq!(
            judge_with_evaluation(&the_content_only_report(), &world),
            Freshness::Current
        );
    }

    /// THE TABLE: each conclusion keeps or loses ONLY what it declared.
    /// The evaluator moved, the evidence of another subject changed and
    /// a foreign relation was withdrawn: the declaring conclusion
    /// expires ONLY by the evaluation, the content-only one by nothing,
    /// and the one that rests on the moved evidence expires by content.
    #[test]
    fn the_table_of_selective_expiration() {
        let world_of_reports = CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), 13)],
            digests: vec![
                ("ev-1".to_string(), "sha256:aaa".to_string()),
                ("ev-other".to_string(), "sha256:MOVED".to_string()),
            ],
            changes: vec![
                ChangedReference {
                    source: GRAPH_SOURCE.to_string(),
                    kind: ReadKind::Relation,
                    resource: "contains|c|d".to_string(),
                    evidence: "ev-foreign".to_string(),
                    what: ChangeKind::Removed,
                },
                ChangedReference {
                    source: EVIDENCE_SOURCE.to_string(),
                    kind: ReadKind::Evidence,
                    resource: "ev-other".to_string(),
                    evidence: "ev-other".to_string(),
                    what: ChangeKind::Changed,
                },
            ],
            unreachable: Vec::new(),
        };
        let moved_evaluation =
            EvaluationStamp::new("v1.2", "assessor/3").with_root("signing-root", "sha256:root-key-digest");
        let world = EvaluationWorld {
            world: world_of_reports,
            evaluation: Some(moved_evaluation),
        };

        // A report that rests on the moved evidence: stale by content.
        let mut content_report = ReadSet::empty();
        content_report.generation(GRAPH_SOURCE, 12);
        content_report.read(ReadStamp::evidence("ev-other", "sha256:old"));
        content_report.read(ReadStamp::relation("contains|e|f", "ev-other"));
        match judge_with_evaluation(&content_report, &world) {
            Freshness::Stale { changed } => {
                assert_eq!(changed.len(), 1, "{changed:?}");
                assert_eq!(changed[0].kind, ReadKind::Evidence);
            }
            other => panic!("el contenido movido expira: {other:?}"),
        }

        // The declaring report: stale ONLY by the evaluation; the
        // foreign relation and the other evidence do not touch it.
        match judge_with_evaluation(&the_declaring_report(), &world) {
            Freshness::Stale { changed } => {
                assert!(changed
                    .iter()
                    .all(|change| change.source == EVALUATION_SOURCE),
                    "solo la evaluacion lo toca: {changed:?}");
            }
            other => panic!("el cambio de evaluacion expira lo declarado: {other:?}"),
        }

        // The content-only report: nothing it declared moved.
        assert_eq!(
            judge_with_evaluation(&the_content_only_report(), &world),
            Freshness::Current
        );
    }

    /// The analysis key's input carries the declared evaluation: the
    /// same content under another evaluator version does NOT share the
    /// key, and under the same evaluation it does. The dependency enters
    /// the key's input, not a parallel side.
    #[test]
    fn the_analysis_key_input_changes_with_the_declared_evaluation() {
        let under_two = the_declaring_report();
        let mut under_three = the_declaring_report();
        under_three.declare_trust_evaluation(
            &EvaluationStamp::new("v1.2", "assessor/3")
                .with_root("signing-root", "sha256:root-key-digest"),
        );
        let again_two = the_declaring_report();

        assert_ne!(
            under_two.analysis_key_input(),
            under_three.analysis_key_input(),
            "otra version de evaluador es otra clave"
        );
        assert_eq!(
            under_two.analysis_key_input(),
            again_two.analysis_key_input(),
            "la misma evaluacion es la misma clave"
        );
        // And a content-only analysis never shares a key with a
        // declaring one: the declaration itself is part of the input.
        assert_ne!(
            under_two.analysis_key_input(),
            the_content_only_report().analysis_key_input()
        );
    }

    /// THE PLAN: reuse is counted with its ESTIMATE, reevaluation with
    /// its reason, the uncertain go to the queue, and the measured time
    /// is the caller's, distinct from the estimate.
    #[test]
    fn the_plan_counts_reuse_reevaluation_reason_and_queue() {
        let moved_evaluation =
            EvaluationStamp::new("v1.2", "assessor/3").with_root("signing-root", "sha256:root-key-digest");
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(moved_evaluation),
        };

        let mut uncertain = ReadSet::empty();
        // The content could not be established during the original
        // read: the manifest says so, and no matching world can make it
        // current. Its evidence otherwise still stands.
        uncertain.generation(INCOMPLETE_CONTENT_SOURCE, 0);
        uncertain.read(ReadStamp::evidence("ev-1", "sha256:aaa"));

        let conclusions = [
            ("declaring", &the_declaring_report()),
            ("content-only", &the_content_only_report()),
            ("uncertain", &uncertain),
        ];
        let mut plan = plan_reeval(conclusions, &world, 500);
        assert_eq!(plan.reused, 1, "solo el que no declaro se reutiliza");
        assert_eq!(plan.reevaluated, 1, "el declarante se reevalua");
        assert_eq!(plan.queued, 1, "el incierto va a la cola");
        assert_eq!(plan.queue_depth(), 1);
        assert_eq!(plan.estimated_avoided_ms, 500, "la ESTIMACION de lo reutilizado");
        assert_eq!(plan.measured_ms, None, "nadie ha medido todavia");

        // The reason names the evaluator version it said before.
        let entry = plan
            .entries
            .iter()
            .find(|entry| entry.conclusion == "declaring")
            .expect("the declaring entry");
        match &entry.decision {
            ReevalDecision::Reevaluate {
                reason: ReevalReason::EvaluationChanged { what, previous },
            } => {
                assert_eq!(what, EVALUATION_EVALUATOR_RESOURCE);
                assert_eq!(previous, "assessor/2");
            }
            other => panic!("el motivo es el cambio de evaluacion: {other:?}"),
        }
        match &plan.entries[2].decision {
            ReevalDecision::QueueFreshRetrieval { reason } => {
                assert!(!reason.is_empty(), "la cola dice por que: {reason}");
            }
            other => panic!("el incierto va a la cola: {other:?}"),
        }

        // The measured time is filled by whoever executes, and stays
        // DISTINCT from the estimate.
        plan.measured(120);
        assert_eq!(plan.measured_ms, Some(120));
        assert_ne!(plan.measured_ms, Some(plan.estimated_avoided_ms));
    }

    /// Reuse of an analysis whose content did not change: a policy
    /// reevaluation elsewhere does not re-run it, and the estimate says
    /// what was avoided. The plan of a STILL world reuses everything it
    /// can check.
    #[test]
    fn an_unchanged_content_analysis_is_reused_while_its_dependencies_hold() {
        let world = EvaluationWorld {
            world: the_still_world(),
            evaluation: Some(the_evaluation()),
        };
        let conclusions = [
            ("declaring", &the_declaring_report()),
            ("content-only", &the_content_only_report()),
        ];
        let plan = plan_reeval(conclusions, &world, 250);
        assert_eq!(plan.reused, 2, "nada movio: todo se reutiliza");
        assert_eq!(plan.reevaluated, 0);
        assert_eq!(plan.queued, 0);
        assert_eq!(plan.estimated_avoided_ms, 500);
    }

    /// The canonical form and the generation are stable and move with
    /// any of their parts: the versioned change is one digest, said the
    /// same way the graph's generations are.
    #[test]
    fn the_evaluation_generation_is_stable_and_moves_with_its_parts() {
        let first = the_evaluation();
        let same = the_evaluation();
        assert_eq!(first.canonical(), same.canonical());
        assert_eq!(first.generation_value(), same.generation_value());
        assert_ne!(
            first.generation_value(),
            EvaluationStamp::new("v1.2", "assessor/3")
                .with_root("signing-root", "sha256:root-key-digest")
                .generation_value()
        );
        assert_ne!(
            first.generation_value(),
            EvaluationStamp::new("v1.2", "assessor/2")
                .with_root("signing-root", "sha256:other")
                .generation_value()
        );
        // The versioned change says root by root what moved.
        let moved = EvaluationStamp::new("v1.2", "assessor/2")
            .with_root("signing-root", "sha256:new-key");
        let changes = moved.changes_from(&first);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].what, ChangeKind::Changed);
    }
}
