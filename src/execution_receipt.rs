//! The execution receipt v1 and the adapter that exports it from PipelineK
//! (HSP-323 slice 8, origin HSP-37).
//!
//! A digest without the receipt of the execution that produced it is not
//! evidence of anything. The receipt is the binding between three things: the
//! digest of the artifact, the run that produced it and the source revision it
//! was built from.
//!
//! # What lives here
//!
//! - [`ExecutionReceiptV1`]: the closed contract. It has no free-form field, so
//!   nothing a pipeline printed (a secret, a token in a log line) can ride in
//!   it, and every field has a validated charset.
//! - [`export_from_pipelinek`]: the adapter. It reads the **public** output of a
//!   pinned PipelineK (`pipelinek version --json` and
//!   `pipelinek events --typed <runId>`) and copies only whitelisted fields.
//! - [`ReceiptIngestor`]: the admission of a receipt through the evidence
//!   pipeline that already exists (`EvidenceIngestion`), linking it to the
//!   artifact by its exact identity.
//!
//! # Trust model (what a receipt does and does not prove)
//!
//! A receipt proves one thing: the digest it declares is the digest of the
//! bytes Hodei holds for the artifact (the service re-hashes them). It does
//! **not** prove who produced it. The producer is **not authenticated**: anyone
//! who holds the Cedar action `IngestExecutionReceipt` can write a receipt
//! that names any run id and any revision, and PipelineK's events do not carry
//! the digest or the revision at all (the exporter declares them).
//!
//! Because of that a receipt is recorded as evidence that is **Unverified**
//! (method `exporter-declared`), and it can never make the `builder_trust`
//! dimension `Verified`. A `Verified` builder needs a receipt signed by a
//! pinned key of the producer: that is a later slice and a product decision.
//! The full statement is in `docs/security/execution-receipts.md`.
//!
//! # The authenticated provenance
//!
//! What was left for a later slice is here: the admission of ONE build
//! evidence that the producer **authenticated**. The contract is versioned
//! and explicit, and it reuses the standard shapes the verifiers of the
//! evidence crate already read:
//!
//! - a **DSSE envelope** whose payload type is the in-toto one, signed over
//!   the PAE with an ECDSA P-256 key of the producer's trust root;
//! - an **in-toto Statement v1** whose predicate type is the SLSA provenance
//!   one: the subject names the artifact digest, `runDetails.builder.id`
//!   names the builder, `runDetails.metadata.invocationId` names the run,
//!   and `buildDefinition.resolvedDependencies` carries the build materials
//!   (the source revision among them, as a dependency with its digest).
//!
//! The contract identifier admitted by this release is
//! [`PROVENANCE_CONTRACT`]. Its bindings are checked, never assumed: the
//! statement must name the digest of the artifact it is offered for, the
//! run id of the receipt it derives from, and the source revision the
//! receipt declares among its materials. The chain verification is the one
//! of the evidence crate: signature, root policy, subject and pinned
//! identity. A correct checksum over the bytes never vouches for a builder:
//! a statement whose builder is outside the expectation is refused even
//! when every digest holds.
//!
//! A verified statement is projected onto the lineage as the relations
//! the graph defines for a build - one evidence delivery per relation, all
//! carrying the same signed statement as their content: `Build` ->
//! `Produced` -> `Artifact`, `Build` -> `UsedSource` -> `SourceRevision`,
//! and the source revision the build came from -> `Triggered` -> the
//! build. A material the statement does not identify is not invented: what
//! the exporter does not know stays unknown.
//!
//! What this admission still does **not** prove: that the real PipelineK
//! issued the statement. The roots and the expectations come from the
//! deployment; a statement signed by a key the deployment pins verifies
//! within that trust, and nothing more. The trust model of the receipt v1
//! is untouched: the declared receipt keeps its `exporter-declared` /
//! `Unverified` record, and the authenticated evidence never rewrites what
//! the receipt proved.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_evidence::domain::standards::attestation::{
    AttestationStatement, AttestationVerification, IN_TOTO_PAYLOAD_TYPE, IN_TOTO_STATEMENT_TYPE,
    SLSA_PROVENANCE_PREDICATE_TYPE, SignatureFailure,
};
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence::standards::{ExpectedIdentity, TrustRoots, cosign_verify};
use hodei_evidence::{
    ContentDigest, ContentStore, EvidenceIngestion, EvidenceType, EvidenceVerification,
    IngestionEnvelope, IngestionOutcome, IngestionRequest, NodeKind, Normalization, Producer,
    RelationClaim, RelationType, SourceRef, StoreError,
};
use hodei_evidence_storage::{
    DgraphEventLedger, DgraphEvidenceStore, HmacEnvelopeAuthenticator, ProducerCredentials,
};
use hodei_graph_client::GraphClient;
use hodei_hub::blob::{BlobError, BlobStore};
use kernel::Hrn;
use serde::{Deserialize, Serialize};

/// The version of PipelineK this adapter is pinned to.
///
/// The receipt spec says no consumer may negotiate compatibility from a
/// `0.x` producer version, so the adapter accepts exactly one version of the
/// producer and refuses any other until the pin is moved on purpose.
pub const PINNED_PIPELINEK_VERSION: &str = "0.97.0";

/// The schema identifier of the receipt.
pub const RECEIPT_SCHEMA: &str = "hodei.execution-receipt/1";

/// How far in the future the finish time of a receipt may be (clock skew).
pub const FUTURE_TOLERANCE_SECS: i64 = 300;

/// The earliest finish time a receipt may claim.
pub const EARLIEST_FINISH: &str = "2024-01-01T00:00:00Z";

/// The producer name a receipt of this adapter carries.
pub const PRODUCER_NAME: &str = "pipelinek";

/// The identifier of the authenticated provenance contract this release
/// admits. It names the schema of the statement the contract expects: a DSSE
/// envelope over an in-toto Statement v1 with the SLSA provenance predicate,
/// bound to the receipt it derives from.
pub const PROVENANCE_CONTRACT: &str = "hodei.pipelinek.provenance/1";

/// The schema version of that contract.
pub const PROVENANCE_CONTRACT_VERSION: &str = "1";

/// The normalizer that read the statement.
pub const PROVENANCE_NORMALIZER: &str = "hodei-pipelinek-provenance";

/// The version of that normalizer.
pub const PROVENANCE_NORMALIZER_VERSION: &str = "1.0.0";

/// The verification method an admitted provenance is recorded with.
pub const PROVENANCE_METHOD: &str = "dsse-chain";

/// The material digest key of a source revision of the length of a short
/// commit hash.
pub const SOURCE_REVISION_KEY_SHORT: &str = "gitCommit";

/// The material digest key of a source revision of the length of a full
/// sha256.
pub const SOURCE_REVISION_KEY_LONG: &str = "sha256";

/// The producer of the receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReceiptProducer {
    /// The producer name (always `pipelinek` in this release).
    pub name: String,
    /// The exact product version that ran the pipeline.
    pub version: String,
}

/// The execution receipt, version 1.
///
/// The field order is the serialization order: the canonical bytes of a
/// receipt are `serde_json::to_vec` of this struct, so the same receipt always
/// has the same bytes and the same digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReceiptV1 {
    /// Always [`RECEIPT_SCHEMA`].
    pub schema: String,
    /// Who ran the pipeline.
    pub producer: ReceiptProducer,
    /// The run id the producer gave to the execution.
    pub run_id: String,
    /// How the run ended. Only `success` can be linked.
    pub outcome: String,
    /// The source revision the run built from, as declared by the exporter.
    pub source_revision: String,
    /// The digest of the artifact the run produced, `sha256:<64 hex>`.
    pub subject_digest: String,
    /// When the run finished (RFC 3339), as the producer recorded it.
    pub finished_at: String,
}

/// Why a receipt is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReceiptError {
    /// The schema identifier is not the one this release speaks.
    #[error("the receipt schema is not {RECEIPT_SCHEMA}")]
    Schema,
    /// The producer is not the pinned PipelineK.
    #[error("the producer is not the pinned PipelineK {PINNED_PIPELINEK_VERSION}")]
    Producer,
    /// A field is malformed. The value is never echoed: it may be a secret.
    #[error("the field `{0}` is not well formed")]
    Field(&'static str),
    /// The run did not succeed, so it cannot back a trust lineage.
    #[error("only a run that succeeded can be linked")]
    NotSuccessful,
}

fn is_id_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '-'
}

impl ExecutionReceiptV1 {
    /// Checks the receipt against the contract at the current time.
    pub fn validate(&self) -> Result<(), ReceiptError> {
        self.validate_at(Utc::now())
    }

    /// Checks the receipt against the contract, failing closed, as of `now`.
    ///
    /// The checks are external to any JSON Schema: the producer identity, the
    /// pinned version, the charset of every field and the time of the run,
    /// which cannot be in the future (beyond [`FUTURE_TOLERANCE_SECS`]) nor
    /// before [`EARLIEST_FINISH`]. A value that is not in the expected
    /// charset is refused and never echoed in the error.
    pub fn validate_at(&self, now: DateTime<Utc>) -> Result<(), ReceiptError> {
        if self.schema != RECEIPT_SCHEMA {
            return Err(ReceiptError::Schema);
        }
        if self.producer.name != PRODUCER_NAME || self.producer.version != PINNED_PIPELINEK_VERSION
        {
            return Err(ReceiptError::Producer);
        }
        if !(8..=64).contains(&self.run_id.len()) || !self.run_id.chars().all(is_id_char) {
            return Err(ReceiptError::Field("run_id"));
        }
        let revision = &self.source_revision;
        if !matches!(revision.len(), 40 | 64)
            || !revision
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            return Err(ReceiptError::Field("source_revision"));
        }
        if self.digest().is_none() {
            return Err(ReceiptError::Field("subject_digest"));
        }
        let finished = DateTime::parse_from_rfc3339(&self.finished_at)
            .map_err(|_| ReceiptError::Field("finished_at"))?
            .with_timezone(&Utc);
        let earliest = DateTime::parse_from_rfc3339(EARLIEST_FINISH)
            .expect("a valid constant")
            .with_timezone(&Utc);
        if finished > now + chrono::Duration::seconds(FUTURE_TOLERANCE_SECS) || finished < earliest
        {
            return Err(ReceiptError::Field("finished_at"));
        }
        if self.outcome != "success" {
            return Err(
                if self.outcome.chars().all(is_id_char) && self.outcome.len() < 32 {
                    ReceiptError::NotSuccessful
                } else {
                    ReceiptError::Field("outcome")
                },
            );
        }
        Ok(())
    }

    /// The declared digest of the artifact, when it is a well-formed sha256.
    pub fn digest(&self) -> Option<ContentDigest> {
        let value = self.subject_digest.strip_prefix("sha256:")?;
        let digest = ContentDigest::sha256(value);
        (value == digest.value && digest.is_well_formed()).then_some(digest)
    }

    /// The canonical bytes of the receipt (the evidence content).
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a receipt always serializes")
    }
}

/// Why the export from PipelineK failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExportError {
    /// The PipelineK that produced the events is not the pinned one.
    #[error("PipelineK {found} is not the pinned version {PINNED_PIPELINEK_VERSION}")]
    UnpinnedVersion {
        /// The version that was reported.
        found: String,
    },
    /// The event stream is not a complete, consistent run.
    #[error("the PipelineK event stream is not a complete run: {0}")]
    Events(&'static str),
    /// The receipt the export produced does not satisfy the contract.
    #[error(transparent)]
    Receipt(#[from] ReceiptError),
}

/// The input of the adapter: what the public PipelineK surface printed, and
/// what the exporter declares.
#[derive(Debug, Clone, Copy)]
pub struct PipelinekExport<'a> {
    /// `productVersion` of `pipelinek version --json`.
    pub pipelinek_version: &'a str,
    /// The stdout of `pipelinek events --db <db> --typed <runId>`.
    pub events_jsonl: &'a str,
    /// The stderr of that same command: the `evt-cursor-v1:<runId>:<last
    /// sequence>` trailer PipelineK prints after the last event.
    pub cursor: &'a str,
    /// The digest of the artifact the run produced (`sha256:<hex>`).
    pub subject_digest: &'a str,
    /// The source revision the run built from.
    pub source_revision: &'a str,
}

/// Exports the receipt of a finished PipelineK run.
///
/// The adapter reads only the public event stream (typed JSON lines plus the
/// cursor trailer) and copies four things from it: the run id, the
/// terminal outcome, the time the run finished and nothing else. Everything a
/// pipeline printed stays where it was.
///
/// The stream is checked as a whole before anything is trusted: every event
/// belongs to the same run, the sequence is contiguous from 1, the run started
/// first and finished last, and the cursor trailer names that run and that
/// last sequence. A truncated or spliced stream does not export.
pub fn export_from_pipelinek(
    input: PipelinekExport<'_>,
) -> Result<ExecutionReceiptV1, ExportError> {
    if input.pipelinek_version != PINNED_PIPELINEK_VERSION {
        return Err(ExportError::UnpinnedVersion {
            found: input
                .pipelinek_version
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
                .take(32)
                .collect(),
        });
    }

    let mut run_id: Option<String> = None;
    let mut expected_sequence = 1u64;
    let mut kinds: Vec<String> = Vec::new();
    let mut finished: Option<(String, String)> = None;

    for line in input.events_jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let event: serde_json::Value = serde_json::from_str(line)
            .map_err(|_| ExportError::Events("a line is not a JSON event"))?;
        let event_run = event
            .get("runId")
            .and_then(|v| v.as_str())
            .ok_or(ExportError::Events("an event has no runId"))?;
        match &run_id {
            None => run_id = Some(event_run.to_string()),
            Some(known) if known == event_run => {}
            Some(_) => return Err(ExportError::Events("events of more than one run")),
        }
        let sequence = event
            .get("sequence")
            .and_then(|v| v.as_u64())
            .ok_or(ExportError::Events("an event has no sequence"))?;
        if sequence != expected_sequence {
            return Err(ExportError::Events("the sequence is not contiguous"));
        }
        expected_sequence += 1;
        let kind = event
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or(ExportError::Events("an event has no kind"))?;
        if kind == "RunFinished" {
            if finished.is_some() {
                return Err(ExportError::Events("the run finished more than once"));
            }
            let outcome = event
                .get("outcome")
                .and_then(|v| v.as_str())
                .ok_or(ExportError::Events("the terminal event has no outcome"))?;
            let at = event
                .get("occurredAt")
                .and_then(|v| v.as_str())
                .ok_or(ExportError::Events("the terminal event has no time"))?;
            finished = Some((outcome.to_ascii_lowercase(), at.to_string()));
        } else if finished.is_some() {
            return Err(ExportError::Events("events after the terminal event"));
        }
        kinds.push(kind.to_string());
    }

    let run_id = run_id.ok_or(ExportError::Events("the stream is empty"))?;
    if !kinds.iter().any(|k| k == "RunStarted") {
        return Err(ExportError::Events("the run never started"));
    }
    let (outcome, finished_at) = finished.ok_or(ExportError::Events("the run did not finish"))?;
    let last_sequence = expected_sequence - 1;
    let cursor = input
        .cursor
        .trim()
        .strip_prefix("evt-cursor-v1:")
        .and_then(|rest| rest.rsplit_once(':'))
        .and_then(|(run, sequence)| Some((run, sequence.parse::<u64>().ok()?)));
    match cursor {
        Some((cursor_run, sequence)) if cursor_run == run_id && sequence == last_sequence => {}
        _ => {
            return Err(ExportError::Events(
                "the cursor trailer does not match the run",
            ));
        }
    }

    let receipt = ExecutionReceiptV1 {
        schema: RECEIPT_SCHEMA.to_string(),
        producer: ReceiptProducer {
            name: PRODUCER_NAME.to_string(),
            version: PINNED_PIPELINEK_VERSION.to_string(),
        },
        run_id,
        outcome,
        source_revision: input.source_revision.to_string(),
        subject_digest: input.subject_digest.to_string(),
        finished_at,
    };
    receipt.validate()?;
    Ok(receipt)
}

/// The trust a deployment pins for the producer of the authenticated
/// provenance.
///
/// The roots are the deployment's own: a statement signed by a key that is
/// not one of these revisions never verifies. The builder and the issuer are
/// the identities the deployment expects the producer to speak with. The
/// producer trust is data of the deployment, never of the caller: nothing
/// that arrives in a delivery can add a root, a builder or an issuer.
#[derive(Debug, Clone)]
pub struct ProvenanceTrust {
    /// The trust roots of the producer, as lineages of numbered revisions.
    pub roots: TrustRoots,
    /// The builder identity the statement must name.
    pub builder_id: String,
    /// The issuer the signing root must be pinned to, when the deployment
    /// pins one.
    pub issuer: Option<String>,
}

/// Why an authenticated provenance is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvenanceError {
    /// The deployment carries no producer trust, so nothing can be verified.
    #[error("the deployment carries no producer trust for the provenance")]
    Unconfigured,
    /// The envelope is not a DSSE envelope over a readable statement.
    #[error("the provenance is not a readable statement: {0}")]
    Unreadable(SignatureFailure),
    /// The statement is not the contract this release admits.
    #[error("the statement is not the provenance contract this release admits")]
    NotTheContract,
    /// The chain refused: the signature, the root policy, the subject or the
    /// pinned identity does not hold.
    #[error("the chain refused the provenance: {0}")]
    Refused(SignatureFailure),
    /// The statement is not bound to the receipt it derives from.
    #[error("the provenance is not bound to the receipt it derives from")]
    Unbound,
    /// The source revision the receipt declares is not among the materials
    /// the statement resolves.
    #[error("the source revision of the receipt is not among the materials of the statement")]
    UnknownSource,
    /// The finish time of the statement is outside the accepted bounds.
    #[error("the finish time of the statement is outside the accepted bounds")]
    TimeBounds,
}

/// A provenance the chain verified and whose bindings hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProvenance {
    /// The statement as the chain read it.
    pub statement: AttestationStatement,
    /// The identifier of the key that signed.
    pub signed_by: String,
    /// The lineage of the root that signed, when it is one of the
    /// deployment's.
    pub root_lineage: Option<String>,
    /// The revision of that lineage.
    pub root_revision: Option<u32>,
    /// The source revision the statement resolves, as the receipt declared
    /// it.
    pub source_revision: String,
}

/// Verifies an authenticated provenance against the receipt it derives
/// from, with the trust the deployment pins.
///
/// The checks run in a fixed order and the first one that refuses decides:
///
/// 1. **The envelope** - it must be a DSSE envelope whose payload type is
///    the in-toto one; the PAE puts the type inside the signature, so a
///    statement carried under another type is not this contract.
/// 2. **The chain** - [`cosign_verify`], the one verifier of the evidence
///    crate: the PAE signature against the pinned root, the root policy as
///    of `now`, the subject against the digest of the receipt, and the
///    pinned issuer and builder. A checksum that holds over the bytes proves
///    nothing about the builder: a statement naming a builder outside the
///    expectation is refused with the reason, never admitted.
/// 3. **The contract** - the statement must be the SLSA provenance one, and
///    it must name the builder it was expected to name.
/// 4. **The bindings** - the invocation of the statement must be the run of
///    the receipt, and the source revision of the receipt must be among the
///    materials the statement resolves. A material that is not identified is
///    never invented: it stays unknown.
/// 5. **The time** - the finish time of the statement lives inside the same
///    bounds a receipt's finish time lives in.
pub fn verify_provenance(
    envelope: &str,
    receipt: &ExecutionReceiptV1,
    trust: &ProvenanceTrust,
    now: DateTime<Utc>,
) -> Result<VerifiedProvenance, ProvenanceError> {
    let document: serde_json::Value = serde_json::from_str(envelope)
        .map_err(|error| ProvenanceError::Unreadable(malformed(error)))?;
    let payload_type = document
        .get("payloadType")
        .and_then(serde_json::Value::as_str)
        .ok_or(ProvenanceError::Unreadable(malformed(
            "it has no payload type",
        )))?;
    if payload_type != IN_TOTO_PAYLOAD_TYPE {
        return Err(ProvenanceError::NotTheContract);
    }

    let digest = receipt.digest().ok_or(ProvenanceError::Unbound)?;
    let expected = ExpectedIdentity {
        subject_algorithm: digest.algorithm.to_string(),
        subject_digest: digest.value.clone(),
        issuer: trust.issuer.clone(),
        builder_id: Some(trust.builder_id.clone()),
    };
    let chain = cosign_verify(envelope, &trust.roots, &expected, now);
    let chain = match chain {
        Ok(chain) => chain,
        Err(error) => return Err(ProvenanceError::Unreadable(unreadable_reason(error))),
    };

    let AttestationVerification::Verified { key_id } = &chain.attestation.verification else {
        // The chain names the first refusal it reached: an unknown key, a
        // revoked root, a subject that is not this artifact, an identity
        // that is not the pinned one.
        return Err(match chain.attestation.verification.reason() {
            Some(reason @ SignatureFailure::IncompleteBundle(_)) => {
                ProvenanceError::Unreadable(reason.clone())
            }
            Some(reason) => ProvenanceError::Refused(reason.clone()),
            None => ProvenanceError::Refused(SignatureFailure::NoSignature),
        });
    };

    let statement = chain.attestation.statement.clone();
    if statement.statement_type != IN_TOTO_STATEMENT_TYPE
        || statement.predicate_type != SLSA_PROVENANCE_PREDICATE_TYPE
    {
        return Err(ProvenanceError::NotTheContract);
    }
    if statement.predicate.builder_id != trust.builder_id {
        // The chain refuses a named builder outside the pin; a statement
        // that names none is refused here, and never admitted.
        return Err(ProvenanceError::Refused(
            SignatureFailure::IdentityMismatch {
                expected: trust.builder_id.clone(),
                found: statement.predicate.builder_id.clone(),
            },
        ));
    }
    if statement.predicate.invocation_id != receipt.run_id {
        return Err(ProvenanceError::Unbound);
    }
    let source_revision =
        source_revision_of(&statement, receipt).ok_or(ProvenanceError::UnknownSource)?;
    let finished = statement
        .predicate
        .finished_on
        .as_deref()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|moment| moment.with_timezone(&Utc))
        .ok_or(ProvenanceError::TimeBounds)?;
    let earliest = DateTime::parse_from_rfc3339(EARLIEST_FINISH)
        .expect("a valid constant")
        .with_timezone(&Utc);
    if finished > now + chrono::Duration::seconds(FUTURE_TOLERANCE_SECS) || finished < earliest {
        return Err(ProvenanceError::TimeBounds);
    }

    Ok(VerifiedProvenance {
        statement,
        signed_by: key_id.clone(),
        root_lineage: chain.root_lineage,
        root_revision: chain.root_revision,
        source_revision,
    })
}

/// The reason an envelope could not be read, without echoing its bytes.
fn malformed(reason: impl std::fmt::Display) -> SignatureFailure {
    SignatureFailure::MalformedEnvelope(reason.to_string())
}

/// The reading failure of the chain, as the contract reports it.
fn unreadable_reason(error: hodei_evidence::standards::AttestationError) -> SignatureFailure {
    use hodei_evidence::standards::AttestationError;
    match error {
        AttestationError::MalformedJson(reason)
        | AttestationError::MalformedEnvelope(reason)
        | AttestationError::MalformedStatement(reason) => {
            SignatureFailure::IncompleteBundle(reason)
        }
        AttestationError::UnsupportedStatement(name) => {
            SignatureFailure::UnsupportedStatement(name)
        }
    }
}

/// The source revision of the receipt, when the statement resolves it as one
/// of its materials.
///
/// The supported materials are the ones the contract can carry with an
/// identity: a dependency whose digest names the revision under the key of
/// its length. Materials of other kinds are carried by the statement and
/// stay what they are: declared, and unknown to the lineage.
fn source_revision_of(
    statement: &AttestationStatement,
    receipt: &ExecutionReceiptV1,
) -> Option<String> {
    let keys: &[&str] = if receipt.source_revision.len() == 64 {
        &[SOURCE_REVISION_KEY_LONG]
    } else {
        &[SOURCE_REVISION_KEY_SHORT]
    };
    statement
        .predicate
        .resolved_dependencies
        .iter()
        .find_map(|dependency| {
            keys.iter()
                .find_map(|key| dependency.digests.get(*key))
                .filter(|found| **found == receipt.source_revision)
                .map(|_| receipt.source_revision.clone())
        })
}

/// The node of a build the lineage names by the run of the receipt.
fn build_hrn(subject: &Hrn, run_id: &str) -> Hrn {
    Hrn::with_region(
        subject.partition().to_string(),
        subject.service().to_string(),
        subject.region().to_string(),
        subject.account_id().to_string(),
        "Build".to_string(),
        run_id.to_string(),
    )
}

/// The node of a source revision the lineage names by the revision the
/// receipt declares.
fn source_revision_hrn(subject: &Hrn, revision: &str) -> Hrn {
    Hrn::with_region(
        subject.partition().to_string(),
        subject.service().to_string(),
        subject.region().to_string(),
        subject.account_id().to_string(),
        "SourceRevision".to_string(),
        revision.to_string(),
    )
}

/// How an ingestion ended, in the terms of the surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Linked {
    /// The receipt was admitted for the first time.
    Created(String),
    /// The same receipt had been admitted: nothing was written.
    Existing(String),
}

/// What a delivery is allowed to do when the same identity already holds
/// different content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevisionPolicy {
    /// The identity is not replaced: a different content is a conflict, and
    /// a revision that slipped in between the read and the write is one
    /// too. This is the receipt contract.
    Refuse,
    /// A different content under the same identity is a new revision: the
    /// previous record stays, the history is not overwritten, and the
    /// projection withdraws the support it held. This is the provenance
    /// contract: the producer may re-sign its statement.
    Revise,
}

/// How one admission ended, before the caller maps it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Admission {
    /// The record was written for the first time.
    Created(String),
    /// The record is a new revision of the one the identity held.
    Revised {
        /// The identity of the new record.
        evidence_id: String,
        /// The record it revises.
        supersedes: String,
    },
    /// The same content had been accepted: nothing was written.
    Existing(String),
}

impl Linked {
    /// The id of the evidence record.
    pub fn evidence_id(&self) -> &str {
        match self {
            Self::Created(id) | Self::Existing(id) => id,
        }
    }
}

/// Why the admission of a receipt failed (the surface maps it to a status).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngestError {
    /// The evidence pipeline refused the delivery.
    #[error("the evidence pipeline refused the receipt")]
    Refused,
    /// The same identity (account, run, digest) already holds a different
    /// receipt: it is not replaced silently.
    #[error("a different receipt already exists for this run and artifact")]
    Conflict,
    /// A store was not available.
    #[error("the evidence store is not available")]
    Unavailable,
}

/// The content store of the evidence over the blob store of the service.
struct BlobBackedContent(Arc<dyn BlobStore>);

#[async_trait]
impl ContentStore for BlobBackedContent {
    async fn put(&self, content: Vec<u8>) -> Result<ContentDigest, StoreError> {
        self.0
            .put(&content)
            .await
            .map_err(|error| StoreError::Unavailable(error.to_string()))
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        match self.0.get(digest).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }

    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        match self.0.length(digest).await {
            Ok(length) => Ok(Some(length)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }
}

/// How a receipt is recorded: **Unverified**, never `Verified`.
///
/// The digest was re-hashed against the stored bytes, but the producer is not
/// authenticated, so nothing here is a proof of who built the artifact.
fn exporter_declared() -> EvidenceVerification {
    EvidenceVerification {
        status: hodei_evidence::VerificationStatus::Unverified,
        method: Some("exporter-declared".to_string()),
        verified_by: None,
    }
}

/// The bounds of the admission: the largest artifact that is re-hashed and how
/// many admissions run at once. They bound the CPU and the I/O one caller can
/// make the service spend.
#[derive(Clone)]
pub struct ReceiptLimits {
    /// The largest artifact, in bytes, whose bytes are re-hashed.
    pub max_artifact_bytes: u64,
    /// Admissions in flight.
    pub concurrency: Arc<tokio::sync::Semaphore>,
}

impl ReceiptLimits {
    /// Limits of a given size and concurrency.
    pub fn new(max_artifact_bytes: u64, concurrency: usize) -> Self {
        Self {
            max_artifact_bytes,
            concurrency: Arc::new(tokio::sync::Semaphore::new(concurrency)),
        }
    }
}

impl Default for ReceiptLimits {
    fn default() -> Self {
        Self::new(1024 * 1024 * 1024, 4)
    }
}

/// The admission of execution receipts over the evidence pipeline.
///
/// The service has already authenticated the caller, authorized the action and
/// verified the digest against the bytes when it gets here. The evidence
/// pipeline asks for a vouched envelope, so the service vouches for it with a
/// secret that exists only for this one delivery and only for this account.
///
/// The same ingestor admits the authenticated provenance when the deployment
/// pins producer trust for it ([`ReceiptIngestor::with_producer_trust`]).
/// Without that trust the admission refuses closed: nothing verifies against
/// roots that were never pinned.
#[derive(Clone)]
pub struct ReceiptIngestor {
    evidence: Arc<DgraphEvidenceStore>,
    client: Arc<GraphClient>,
    producer_trust: Option<ProvenanceTrust>,
}

impl ReceiptIngestor {
    /// An ingestor over the evidence store and the graph client of the profile.
    pub fn new(evidence: Arc<DgraphEvidenceStore>, client: Arc<GraphClient>) -> Self {
        Self {
            evidence,
            client,
            producer_trust: None,
        }
    }

    /// The ingestor, with the producer trust of the deployment pinned.
    ///
    /// The trust is data of the deployment: the wiring carries it, and no
    /// delivery can add to it.
    pub fn with_producer_trust(mut self, trust: ProvenanceTrust) -> Self {
        self.producer_trust = Some(trust);
        self
    }

    /// Admits a **validated** receipt as evidence about `subject`.
    ///
    /// The external identity names the account, the run and the digest: two
    /// accounts that happen to share a run id never share a record, a run
    /// that produced two artifacts yields two independent records, and two
    /// runs that produced the same digest yield two independent records.
    pub async fn ingest(
        &self,
        account: &str,
        subject: Hrn,
        receipt: &ExecutionReceiptV1,
        content: Arc<dyn BlobStore>,
    ) -> Result<Linked, IngestError> {
        let digest = receipt.digest().ok_or(IngestError::Refused)?;
        let bytes = receipt.canonical_bytes();
        let observed_at = DateTime::parse_from_rfc3339(&receipt.finished_at)
            .map_err(|_| IngestError::Refused)?
            .with_timezone(&Utc);

        let external_id = format!("{account}/{}/{digest}", receipt.run_id);
        let envelope = IngestionEnvelope {
            producer: Producer::new("connector", PRODUCER_NAME)
                .with_version(receipt.producer.version.clone()),
            tenant_hrn: subject.clone(),
            subject_refs: vec![subject],
            evidence_type: EvidenceType::BuildMetadata,
            schema_uri: Some(RECEIPT_SCHEMA.to_string()),
            schema_version: Some("1".to_string()),
            source: SourceRef::by_external_id(external_id),
            content_digest: ContentDigest::of_bytes(&bytes),
            observed_at,
            valid_from: None,
            valid_to: None,
            verification: exporter_declared(),
            normalization: Normalization::new("hodei-execution-receipt", "1.0.0"),
            correlation_id: None,
            relation_claim: None,
            signature: String::new(),
        };
        match self
            .admit(account, envelope, bytes, content, RevisionPolicy::Refuse)
            .await?
        {
            Admission::Created(id) => Ok(Linked::Created(id)),
            Admission::Existing(id) => Ok(Linked::Existing(id)),
            // The receipt contract refuses revisions: this arm is the
            // conflict the policy already decided above.
            Admission::Revised { .. } => Err(IngestError::Conflict),
        }
    }

    /// Admits an **authenticated** build provenance about the artifact of
    /// `subject`, bound to the receipt it derives from.
    ///
    /// The statement is verified through the chain against the producer
    /// trust the deployment pins, and its bindings are checked against the
    /// receipt: the subject digest, the run and the source revision. What
    /// verifies is projected onto the lineage as the relations a build
    /// speaks about, one delivery per relation, all carrying the SAME
    /// signed statement as their content:
    ///
    /// - `Build/<run>` `Produced` the artifact of `subject`;
    /// - `Build/<run>` `UsedSource` the source revision the receipt declares;
    /// - that source revision `Triggered` the build.
    ///
    /// A material the statement does not resolve is not invented: only the
    /// supported material of the source revision materializes, and what the
    /// exporter does not know stays unknown. The record of the receipt is
    /// never touched: the provenance is its own evidence, and it does not
    /// rewrite what the declared receipt proved.
    ///
    /// The caller retains the statement content against collection, as the
    /// receipt surface retains the receipt bytes with its hold.
    pub async fn ingest_provenance(
        &self,
        account: &str,
        subject: Hrn,
        receipt: &ExecutionReceiptV1,
        envelope: &str,
        content: Arc<dyn BlobStore>,
        correlation_id: Option<String>,
    ) -> Result<ProvenanceLinked, ProvenanceIngestError> {
        let trust = self
            .producer_trust
            .as_ref()
            .ok_or(ProvenanceError::Unconfigured)
            .map_err(ProvenanceIngestError::Contract)?;
        let verified = verify_provenance(envelope, receipt, trust, Utc::now())
            .map_err(ProvenanceIngestError::Contract)?;
        let bytes = envelope.as_bytes().to_vec();
        let observed_at = DateTime::parse_from_rfc3339(&receipt.finished_at)
            .map_err(|_| ProvenanceIngestError::Refused)?
            .with_timezone(&Utc);

        let producer = Producer::new("connector", PRODUCER_NAME)
            .with_version(receipt.producer.version.clone());
        let verification = EvidenceVerification {
            status: hodei_evidence::VerificationStatus::Verified,
            method: Some(PROVENANCE_METHOD.to_string()),
            verified_by: Some(verified.signed_by.clone()),
        };
        let digest = receipt.digest().ok_or(ProvenanceIngestError::Refused)?;
        let receipt_external_id = format!("{account}/{}/{digest}", receipt.run_id);
        let build = build_hrn(&subject, &receipt.run_id);
        let revision = source_revision_hrn(&subject, &verified.source_revision);

        let claim_delivery = |suffix: &str, claim: RelationClaim| IngestionEnvelope {
            producer: producer.clone(),
            tenant_hrn: subject.clone(),
            subject_refs: vec![subject.clone()],
            evidence_type: EvidenceType::Provenance,
            schema_uri: Some(PROVENANCE_CONTRACT.to_string()),
            schema_version: Some(PROVENANCE_CONTRACT_VERSION.to_string()),
            source: SourceRef::by_external_id(format!("{receipt_external_id}{suffix}")),
            content_digest: ContentDigest::of_bytes(&bytes),
            observed_at,
            valid_from: None,
            valid_to: None,
            verification: verification.clone(),
            normalization: Normalization::new(PROVENANCE_NORMALIZER, PROVENANCE_NORMALIZER_VERSION),
            correlation_id: correlation_id.clone(),
            relation_claim: Some(claim),
            signature: String::new(),
        };

        let produced = self
            .admit(
                account,
                claim_delivery(
                    "#produced",
                    RelationClaim {
                        relation: RelationType::Produced,
                        from: build.clone(),
                        to: subject.clone(),
                        from_kind: NodeKind::Build,
                        to_kind: NodeKind::Artifact,
                    },
                ),
                bytes.clone(),
                content.clone(),
                RevisionPolicy::Revise,
            )
            .await
            .map_err(ProvenanceIngestError::from)?;
        let used_source = self
            .admit(
                account,
                claim_delivery(
                    "#used_source",
                    RelationClaim {
                        relation: RelationType::UsedSource,
                        from: build.clone(),
                        to: revision.clone(),
                        from_kind: NodeKind::Build,
                        to_kind: NodeKind::SourceRevision,
                    },
                ),
                bytes.clone(),
                content.clone(),
                RevisionPolicy::Revise,
            )
            .await
            .map_err(ProvenanceIngestError::from)?;

        let triggered = self
            .admit(
                account,
                claim_delivery(
                    "#triggered",
                    RelationClaim {
                        relation: RelationType::Triggered,
                        from: revision.clone(),
                        to: build.clone(),
                        from_kind: NodeKind::SourceRevision,
                        to_kind: NodeKind::Build,
                    },
                ),
                bytes,
                content,
                RevisionPolicy::Revise,
            )
            .await
            .map_err(ProvenanceIngestError::from)?;

        Ok(ProvenanceLinked {
            produced: claim_linked_of(produced),
            used_source: claim_linked_of(used_source),
            triggered: claim_linked_of(triggered),
        })
    }

    /// Admits a prepared envelope and its content through the evidence
    /// pipeline.
    ///
    /// The delivery is idempotent: the same identity with the same content is
    /// the acceptance that already exists, and nothing is written again. What
    /// a different content under the same identity is decides the policy: a
    /// conflict for the receipt, a revision for the provenance. (A race
    /// between the look and the write is documented in
    /// docs/security/execution-receipts.md.)
    async fn admit(
        &self,
        account: &str,
        mut envelope: IngestionEnvelope,
        bytes: Vec<u8>,
        content: Arc<dyn BlobStore>,
        policy: RevisionPolicy,
    ) -> Result<Admission, IngestError> {
        let previous = self
            .evidence
            .find_by_external_id(
                &envelope.producer,
                envelope.source.external_id.as_deref().unwrap_or_default(),
            )
            .await
            .map_err(|_| IngestError::Unavailable)?;
        if policy == RevisionPolicy::Refuse
            && let Some(previous) = previous
            && previous.content().digest != envelope.content_digest
        {
            return Err(IngestError::Conflict);
        }

        let ledger = DgraphEventLedger::open(self.client.clone(), account)
            .await
            .map_err(|_| IngestError::Unavailable)?;
        let authenticator = Arc::new(HmacEnvelopeAuthenticator::new());
        let secret: [u8; 32] = rand::random();
        authenticator.register(
            PRODUCER_NAME,
            ProducerCredentials {
                secret: secret.to_vec(),
                accounts: vec![account.to_string()],
            },
        );
        let ingestion = EvidenceIngestion::new(
            Arc::new(BlobBackedContent(content)),
            self.evidence.clone(),
            Arc::new(ledger),
            authenticator.clone(),
        );

        envelope.signature = authenticator.sign(&envelope).ok_or(IngestError::Refused)?;

        let outcome = ingestion
            .ingest(IngestionRequest {
                envelope,
                content: bytes,
            })
            .await
            .map_err(|_| IngestError::Unavailable)?;
        match outcome {
            IngestionOutcome::Accepted { evidence_id, .. } => {
                Ok(Admission::Created(evidence_id.to_string()))
            }
            IngestionOutcome::AlreadyAccepted { evidence_id } => {
                Ok(Admission::Existing(evidence_id.to_string()))
            }
            // Only reachable under the refusing policy when another delivery
            // slipped in between the check above and the write: the revision
            // exists, and it is reported as the conflict it is.
            IngestionOutcome::Revised {
                evidence_id,
                supersedes,
                ..
            } => match policy {
                RevisionPolicy::Revise => Ok(Admission::Revised {
                    evidence_id: evidence_id.to_string(),
                    supersedes: supersedes.to_string(),
                }),
                RevisionPolicy::Refuse => Err(IngestError::Conflict),
            },
            IngestionOutcome::Rejected { .. } => Err(IngestError::Refused),
        }
    }
}

/// How one claim of an admitted provenance ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimLinked {
    /// The claim was linked for the first time.
    Created(String),
    /// The statement is a new revision of the claim: the projection
    /// withdraws the support the previous statement held.
    Revised {
        /// The identity of the record of the new statement.
        evidence_id: String,
        /// The record of the statement it revises.
        supersedes: String,
    },
    /// The same statement had been linked: nothing was written.
    Existing(String),
}

impl ClaimLinked {
    /// The id of the evidence record the claim ended with.
    pub fn evidence_id(&self) -> &str {
        match self {
            Self::Created(id)
            | Self::Existing(id)
            | Self::Revised {
                evidence_id: id, ..
            } => id,
        }
    }
}

/// How the projection of an admitted provenance ended, one link per claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceLinked {
    /// The link of the produced claim: the build that produced the artifact.
    pub produced: ClaimLinked,
    /// The link of the used-source claim: the build that used the revision.
    pub used_source: ClaimLinked,
    /// The link of the triggered claim: the revision that the build came
    /// from, named the way the lineage walk reads it.
    pub triggered: ClaimLinked,
}

/// Maps an admission to the claim it left behind.
fn claim_linked_of(admission: Admission) -> ClaimLinked {
    match admission {
        Admission::Created(id) => ClaimLinked::Created(id),
        Admission::Revised {
            evidence_id,
            supersedes,
        } => ClaimLinked::Revised {
            evidence_id,
            supersedes,
        },
        Admission::Existing(id) => ClaimLinked::Existing(id),
    }
}

/// Why the admission of an authenticated provenance failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvenanceIngestError {
    /// The statement or its bindings do not satisfy the contract.
    #[error(transparent)]
    Contract(#[from] ProvenanceError),
    /// The evidence pipeline refused the delivery.
    #[error("the evidence pipeline refused the provenance")]
    Refused,
    /// The same identity (account, run, claim) already holds a different
    /// statement: it is not replaced silently.
    #[error("a different statement already exists for this run and claim")]
    Conflict,
    /// A store was not available.
    #[error("the evidence store is not available")]
    Unavailable,
}

impl From<IngestError> for ProvenanceIngestError {
    fn from(error: IngestError) -> Self {
        match error {
            IngestError::Refused => Self::Refused,
            IngestError::Conflict => Self::Conflict,
            IngestError::Unavailable => Self::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statement the producer root signed for the artifact of the
    /// fixtures, bound to its receipt.
    const PROVENANCE_GOOD: &str =
        include_str!("../tests/fixtures/provenance/provenance-good.dsse.json");
    /// The same subject signed with a builder outside the expectation.
    const PROVENANCE_FOREIGN_BUILDER: &str =
        include_str!("../tests/fixtures/provenance/provenance-foreign-builder.dsse.json");
    /// A statement that speaks about another digest.
    const PROVENANCE_WRONG_DIGEST: &str =
        include_str!("../tests/fixtures/provenance/provenance-wrong-digest.dsse.json");
    /// A statement whose invocation is not the run of the receipt.
    const PROVENANCE_UNBOUND_RUN: &str =
        include_str!("../tests/fixtures/provenance/provenance-unbound-run.dsse.json");
    /// A statement whose signature does not hold.
    const PROVENANCE_BAD_SIGNATURE: &str =
        include_str!("../tests/fixtures/provenance/provenance-bad-signature.dsse.json");
    /// The revision of the good statement: the same binding, later finish.
    const PROVENANCE_REVISED: &str =
        include_str!("../tests/fixtures/provenance/provenance-revised.dsse.json");
    /// The raw public point of the producer root of the fixtures.
    const PRODUCER_ROOT_POINT: &str =
        include_str!("../tests/fixtures/provenance/producer-root-public-point.hex");

    /// The key identifier the fixtures name.
    const PRODUCER_ROOT_KEY_ID: &str = "pipelinek-producer-root-v1";

    /// The builder the fixtures name and the deployment pins.
    const PRODUCER_BUILDER: &str = "https://builders.pipelinek.example/pipelinek/0.97.0";

    /// The issuer the producer root is pinned to.
    const PRODUCER_ISSUER: &str = "pipelinek.example";

    /// The run the fixtures are bound to.
    const PROVENANCE_RUN: &str = "d4f0b1c2-3a4e-4f5a-8b7c-9d0e1f2a3b4c";

    /// The source revision the fixtures resolve.
    const PROVENANCE_REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The bytes of the artifact the good statement speaks about. Their
    /// sha256 is the subject of the fixture, and every delivery re-hashes
    /// them against it.
    const PROVENANCE_ARTIFACT: &[u8] = b"pipelinek provenance artifact body\n";

    fn producer_point() -> Vec<u8> {
        PRODUCER_ROOT_POINT
            .trim()
            .as_bytes()
            .chunks(2)
            .map(|pair| {
                let text = std::str::from_utf8(pair).expect("the hexadecimal is text");
                u8::from_str_radix(text, 16).expect("the hexadecimal is a byte")
            })
            .collect()
    }

    /// The producer trust of the deployment, pinned to the root of the
    /// fixtures.
    fn producer_trust() -> ProvenanceTrust {
        let mut roots = TrustRoots::new();
        roots.activate(
            hodei_evidence::standards::RootRevision {
                lineage: "pipelinek".to_string(),
                revision: 1,
                key: hodei_evidence::standards::VerificationKey {
                    key_id: PRODUCER_ROOT_KEY_ID.to_string(),
                    point: producer_point(),
                },
                issuer: Some(PRODUCER_ISSUER.to_string()),
                activated_at: DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                    .expect("a timestamp")
                    .with_timezone(&Utc),
                retired_at: None,
                revoked_at: None,
            },
            "the deployment",
            "the root the deployment ships",
        );
        ProvenanceTrust {
            roots,
            builder_id: PRODUCER_BUILDER.to_string(),
            issuer: Some(PRODUCER_ISSUER.to_string()),
        }
    }

    /// The receipt the good statement is bound to.
    fn provenance_receipt() -> ExecutionReceiptV1 {
        let digest = ContentDigest::of_bytes(PROVENANCE_ARTIFACT);
        ExecutionReceiptV1 {
            schema: RECEIPT_SCHEMA.into(),
            producer: ReceiptProducer {
                name: PRODUCER_NAME.into(),
                version: PINNED_PIPELINEK_VERSION.into(),
            },
            run_id: PROVENANCE_RUN.into(),
            outcome: "success".into(),
            source_revision: PROVENANCE_REVISION.into(),
            subject_digest: format!("sha256:{}", digest.value),
            finished_at: "2026-12-01T10:00:00Z".into(),
        }
    }

    /// A pinned pin moment: the fixtures were signed long before.
    fn verification_moment() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-15T12:00:00Z")
            .expect("a timestamp")
            .with_timezone(&Utc)
    }

    fn receipt() -> ExecutionReceiptV1 {
        ExecutionReceiptV1 {
            schema: RECEIPT_SCHEMA.into(),
            producer: ReceiptProducer {
                name: PRODUCER_NAME.into(),
                version: PINNED_PIPELINEK_VERSION.into(),
            },
            run_id: "cfe8ac79-950d-4696-84ac-a36a241e3ce5".into(),
            outcome: "success".into(),
            source_revision: "a".repeat(40),
            subject_digest: format!("sha256:{}", "b".repeat(64)),
            finished_at: "2026-11-27T07:09:05.256682164Z".into(),
        }
    }

    fn stream(run: &str, outcome: &str) -> String {
        format!(
            "{{\"runId\":\"{run}\",\"sequence\":1,\"kind\":\"RunCorrelated\"}}\n\
             {{\"runId\":\"{run}\",\"sequence\":2,\"kind\":\"RunStarted\"}}\n\
             {{\"runId\":\"{run}\",\"sequence\":3,\"kind\":\"RunFinished\",\"outcome\":\"{outcome}\",\"occurredAt\":\"2026-11-27T07:09:05.256682164Z\"}}\n"
        )
    }

    const RUN: &str = "cfe8ac79-950d-4696-84ac-a36a241e3ce5";

    fn input<'a>(events: &'a str, version: &'a str) -> PipelinekExport<'a> {
        input_with(
            events,
            version,
            "evt-cursor-v1:cfe8ac79-950d-4696-84ac-a36a241e3ce5:3\n",
        )
    }

    fn input_with<'a>(events: &'a str, version: &'a str, cursor: &'a str) -> PipelinekExport<'a> {
        PipelinekExport {
            pipelinek_version: version,
            events_jsonl: events,
            cursor,
            subject_digest: "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            source_revision: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        }
    }

    #[test]
    fn a_complete_stream_exports_a_valid_receipt() {
        let events = stream("cfe8ac79-950d-4696-84ac-a36a241e3ce5", "success");
        let exported = export_from_pipelinek(input(&events, PINNED_PIPELINEK_VERSION)).unwrap();
        assert_eq!(exported, receipt());
    }

    #[test]
    fn an_unpinned_version_does_not_export() {
        let events = stream("cfe8ac79-950d-4696-84ac-a36a241e3ce5", "success");
        assert!(matches!(
            export_from_pipelinek(input(&events, "0.98.0")),
            Err(ExportError::UnpinnedVersion { .. })
        ));
    }

    #[test]
    fn a_failed_run_never_becomes_a_linkable_receipt() {
        let events = stream("cfe8ac79-950d-4696-84ac-a36a241e3ce5", "failure");
        assert_eq!(
            export_from_pipelinek(input(&events, PINNED_PIPELINEK_VERSION)),
            Err(ExportError::Receipt(ReceiptError::NotSuccessful))
        );
    }

    #[test]
    fn a_truncated_or_spliced_stream_does_not_export() {
        let run = "cfe8ac79-950d-4696-84ac-a36a241e3ce5";
        let full = stream(run, "success");
        // Without the terminal event.
        let cut: String = full.lines().take(2).collect::<Vec<_>>().join("\n");
        assert!(export_from_pipelinek(input(&cut, PINNED_PIPELINEK_VERSION)).is_err());
        // A cursor of another run.
        assert!(
            export_from_pipelinek(input_with(
                &full,
                PINNED_PIPELINEK_VERSION,
                "evt-cursor-v1:aaaaaaaa-950d-4696-84ac-a36a241e3ce5:3"
            ))
            .is_err()
        );
        // A cursor that is missing, or that names another last sequence.
        assert!(export_from_pipelinek(input_with(&full, PINNED_PIPELINEK_VERSION, "")).is_err());
        assert!(
            export_from_pipelinek(input_with(
                &full,
                PINNED_PIPELINEK_VERSION,
                &format!("evt-cursor-v1:{RUN}:2")
            ))
            .is_err()
        );
        // A gap in the sequence.
        let gap = full.replace("\"sequence\":2", "\"sequence\":5");
        assert!(export_from_pipelinek(input(&gap, PINNED_PIPELINEK_VERSION)).is_err());
    }

    #[test]
    fn a_secret_in_any_field_is_refused_and_never_echoed() {
        let secret = "ghp_SuperSecretToken123456";
        let mut bad = receipt();
        bad.source_revision = secret.into();
        let error = bad.validate().unwrap_err();
        assert!(!error.to_string().contains(secret));
        let mut bad = receipt();
        bad.run_id = format!("run {secret}");
        assert!(bad.validate().is_err());
        // Unknown fields cannot smuggle a value either.
        let smuggled = serde_json::to_string(&receipt())
            .unwrap()
            .replace("\"outcome\"", "\"note\":\"x\",\"outcome\"");
        assert!(serde_json::from_str::<ExecutionReceiptV1>(&smuggled).is_err());
    }

    #[test]
    fn the_finish_time_is_bounded() {
        let now = DateTime::parse_from_rfc3339("2026-11-27T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |text: &str| {
            let mut r = receipt();
            r.finished_at = text.into();
            r.validate_at(now)
        };
        assert!(at("2026-11-27T08:03:00Z").is_ok(), "within the tolerance");
        assert_eq!(
            at("2026-11-27T08:06:00Z"),
            Err(ReceiptError::Field("finished_at"))
        );
        assert_eq!(
            at("2999-01-01T00:00:00Z"),
            Err(ReceiptError::Field("finished_at"))
        );
        assert_eq!(
            at("2023-12-31T23:59:59Z"),
            Err(ReceiptError::Field("finished_at"))
        );
        assert_eq!(
            at("1970-01-01T00:00:00Z"),
            Err(ReceiptError::Field("finished_at"))
        );
    }

    #[test]
    fn the_canonical_bytes_are_stable() {
        assert_eq!(receipt().canonical_bytes(), receipt().canonical_bytes());
        let mut other = receipt();
        other.run_id = "cfe8ac79-950d-4696-84ac-a36a241e3ce6".into();
        assert_ne!(receipt().canonical_bytes(), other.canonical_bytes());
    }

    /// The statement the producer signed verifies through the chain, and the
    /// reading names the root, the key and the source revision it resolved.
    #[test]
    fn a_signed_provenance_bound_to_its_receipt_verifies() {
        let trust = producer_trust();
        let verified = verify_provenance(
            PROVENANCE_GOOD,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect("the provenance verifies");

        assert_eq!(verified.signed_by, PRODUCER_ROOT_KEY_ID);
        assert_eq!(verified.root_lineage.as_deref(), Some("pipelinek"));
        assert_eq!(verified.root_revision, Some(1));
        assert_eq!(verified.source_revision, PROVENANCE_REVISION);
        assert_eq!(
            verified.statement.predicate.builder_id.as_str(),
            PRODUCER_BUILDER
        );
        assert_eq!(
            verified.statement.predicate.invocation_id.as_str(),
            PROVENANCE_RUN
        );
    }

    /// A correct checksum over the artifact never vouches for a builder: the
    /// statement names the right digest and still refuses because the
    /// builder it names is outside the expectation.
    #[test]
    fn a_correct_checksum_does_not_vouch_a_builder_outside_the_expectation() {
        let trust = producer_trust();
        let error = verify_provenance(
            PROVENANCE_FOREIGN_BUILDER,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect_err("a foreign builder is refused");

        assert_eq!(
            error,
            ProvenanceError::Refused(SignatureFailure::IdentityMismatch {
                expected: PRODUCER_BUILDER.to_string(),
                found: "https://builders.foreign.example/other@v1".to_string(),
            }),
            "the refusal names the pin: {error}"
        );
    }

    /// A statement that speaks about another digest is a subject mismatch,
    /// even though the signature holds.
    #[test]
    fn a_statement_about_another_digest_is_a_subject_mismatch() {
        let trust = producer_trust();
        let error = verify_provenance(
            PROVENANCE_WRONG_DIGEST,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect_err("a foreign subject is refused");

        assert!(
            matches!(
                error,
                ProvenanceError::Refused(SignatureFailure::SubjectMismatch { .. })
            ),
            "the refusal: {error}"
        );
    }

    /// A statement whose invocation is not the run of the receipt is not
    /// bound to it, and the admission refuses it.
    #[test]
    fn a_statement_not_bound_to_its_receipt_is_refused() {
        let trust = producer_trust();
        let error = verify_provenance(
            PROVENANCE_UNBOUND_RUN,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect_err("an unbound statement is refused");

        assert_eq!(error, ProvenanceError::Unbound, "the refusal: {error}");
    }

    /// A broken signature is refused even though every declared value holds:
    /// the bytes were not said by the pinned key.
    #[test]
    fn a_broken_signature_is_refused_with_a_correct_checksum() {
        let trust = producer_trust();
        let error = verify_provenance(
            PROVENANCE_BAD_SIGNATURE,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect_err("a broken signature is refused");

        assert!(
            !matches!(error, ProvenanceError::NotTheContract),
            "the refusal is the signature, not the shape: {error}"
        );
    }

    /// The revision of the statement is the same contract, and its content
    /// differs from the statement it revises: a redelivery of it revises the
    /// records of the previous statement instead of duplicating them.
    #[test]
    fn the_revision_of_a_statement_is_the_same_contract_with_new_content() {
        let trust = producer_trust();
        let revised = verify_provenance(
            PROVENANCE_REVISED,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect("the revision verifies");
        assert_eq!(revised.source_revision, PROVENANCE_REVISION);

        let good_digest = ContentDigest::of_bytes(PROVENANCE_GOOD.as_bytes());
        let revised_digest = ContentDigest::of_bytes(PROVENANCE_REVISED.as_bytes());
        assert_ne!(
            good_digest, revised_digest,
            "a revision is new content for the same identity"
        );
    }

    /// The supported material of the source revision is resolved by the key
    /// of its length; a material without that digest stays unknown and is
    /// never invented.
    #[test]
    fn the_source_revision_is_resolved_from_a_supported_material() {
        let trust = producer_trust();
        let verified = verify_provenance(
            PROVENANCE_GOOD,
            &provenance_receipt(),
            &trust,
            verification_moment(),
        )
        .expect("the provenance verifies");
        assert_eq!(verified.source_revision, PROVENANCE_REVISION);

        // A receipt whose revision the statement does not resolve: the
        // materials name another revision, and nothing is invented.
        let mut other = provenance_receipt();
        other.source_revision = "f".repeat(40);
        let error = verify_provenance(PROVENANCE_GOOD, &other, &trust, verification_moment())
            .expect_err("an unresolved revision is refused");
        assert_eq!(
            error,
            ProvenanceError::UnknownSource,
            "the refusal: {error}"
        );
    }

    /// The identity of a build and of a source revision is derived from the
    /// identity of the artifact and the values of the receipt, so the same
    /// run is the same node wherever it appears.
    #[test]
    fn the_lineage_nodes_are_derived_from_the_subject_and_the_receipt() {
        let subject = artifact_hrn_for_tests();
        let build = build_hrn(&subject, PROVENANCE_RUN);
        let revision = source_revision_hrn(&subject, PROVENANCE_REVISION);

        assert!(
            build
                .to_string()
                .ends_with(&format!("Build/{PROVENANCE_RUN}")),
            "the build is named by the run: {build}"
        );
        assert!(
            revision
                .to_string()
                .ends_with(&format!("SourceRevision/{PROVENANCE_REVISION}")),
            "the revision is named by the source revision: {revision}"
        );
        assert_eq!(build.account_id(), subject.account_id());
        assert_eq!(revision.account_id(), subject.account_id());
    }

    /// The contract identifier is pinned: a consumer reading a record of the
    /// authenticated provenance reads the schema it was admitted under.
    #[test]
    fn the_provenance_contract_is_versioned_and_pinned() {
        assert_eq!(PROVENANCE_CONTRACT, "hodei.pipelinek.provenance/1");
        assert_eq!(PROVENANCE_CONTRACT_VERSION, "1");
    }

    fn artifact_hrn_for_tests() -> Hrn {
        Hrn::with_region(
            "hodei".to_string(),
            "artifacts".to_string(),
            "eu".to_string(),
            "acme".to_string(),
            "artifact".to_string(),
            format!(
                "widgets/sha256-{}",
                ContentDigest::of_bytes(PROVENANCE_ARTIFACT).value
            ),
        )
    }
}
