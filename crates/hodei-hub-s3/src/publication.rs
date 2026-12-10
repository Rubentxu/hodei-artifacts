//! The publication route: how a write lands, and what the destination
//! says about it afterwards.
//!
//! The route has ONE reason to change: the criterion that decides
//! whether a write is a publication, a deduplication or a repair. That
//! criterion is a single question -- "what is at the key, proven by its
//! bytes?" -- and before the seam it was answered in three places: the
//! small write, the direct complete and the multipart publication each
//! carried its own copy of the settlement, its own vocabulary and its
//! own refusal names. Two of them could disagree about whether a
//! pre-existing object was the content, and a store whose answers
//! disagree has no CAS at all.
//!
//! What lives here:
//!
//! - the vocabulary of the settlement: the attempt (`TheWrite`), the
//!   refusal (`TheRefusal`), the proof accepted (`TheContentProof`),
//!   the verdict about the occupant (`TheOccupant`), the outcome of the
//!   publication (`ThePublication`) and the loser's verdict about the
//!   winner (`WinnerVerdict`). The names are not decoration: a verdict
//!   that says "refused" without saying which refusal, or "written"
//!   without saying on what proof, hides half of what happened;
//! - the settlement itself: the ONE resolution a refused or
//!   acknowledgment-lost write goes through -- look at the
//!   destination, settle the occupant with the honest criterion, and
//!   act on the evidence;
//! - the conditional PUT the publication is built on, and the stamp the
//!   object carries so the next publication can read the head and know
//!   what to expect.
//!
//! The rule the whole module obeys: the bytes are the evidence. The
//! stamp the server wrote about the object is not the hash of the
//! object, and a backend that keeps it across a silent content change
//! keeps a lie -- so a stamp never settles a collision, only the bytes
//! do, and the verdict says which proof it used.

use std::collections::HashMap;

use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::BlobError;
use sha2::{Digest, Sha256};

use crate::store::{DIGEST_METADATA, MAX_WHOLE_VERIFY, S3BlobStore, hex_of, is_not_found};

/// Whether the service error is the no-overwrite precondition: the
/// object was already there when the conditional PUT tried to create it.
/// Whether the service error is the precondition family of a
/// conditional write: the refusal that means "the key is not free".
/// The 412 `PreconditionFailed` is the classic; the **409 `Conflict`**
/// is the code AWS documents for concurrent conditional writers
/// (a delete that lands before a conditional write completes). Both
/// belong to the settle criterion -- the pre-existing object is
/// checked, never a blind retry -- and neither is an outage.
pub(crate) fn is_precondition_failed(
    error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>,
) -> bool {
    matches!(
        ProvideErrorMetadata::code(error),
        Some("PreconditionFailed") | Some("Conflict")
    )
}

/// Which refusal a conditional write met, named apart: the 412 the
/// server evaluated, or the 409 the reference documents for concurrent
/// conditional writers. A verdict that says "refused" without saying
/// which refusal hides half of what happened.
pub(crate) fn the_refusal_of(
    error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>,
) -> TheRefusal {
    if ProvideErrorMetadata::code(error) == Some("Conflict") {
        TheRefusal::Conflict
    } else {
        TheRefusal::Precondition
    }
}

/// Which refusal a conditional write met: the two codes the reference
/// documents for the "the key is not free" family, named apart so a
/// verdict says which one happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TheRefusal {
    /// 412: the server evaluated the precondition and refused the
    /// write.
    Precondition,
    /// 409: the conflict the reference documents between concurrent
    /// conditional writers.
    Conflict,
}

/// How a write's attempt ended on the wire, before any settlement: the
/// facts every verdict is built on. Every write route reduces its
/// attempt to one of these, and the settlement that follows is the
/// same one for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TheWrite {
    /// The write went in; `proven_free` says an accredited
    /// create-if-absent condition proved the destination free when it
    /// did. A write without that proof lands unchecked by the server,
    /// and its destination is looked at before anything is claimed.
    Landed { proven_free: bool },
    /// A condition was evaluated and refused the write: the key was
    /// occupied, and the occupant is settled -- never rewritten blind.
    Refused(TheRefusal),
    /// The write's answer never arrived: whether it landed is settled
    /// by looking at the destination, never by reporting a failure the
    /// store has not proven.
    AckLost,
}

/// The evidence a settlement accepted, named so a stamp is never
/// mistaken for the hash it stands next to: the bytes -- in hand or
/// streamed -- are the answer, and only they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TheContentProof {
    /// The occupant's bytes, streamed and hashed in one pass.
    StreamedHash,
    /// The bytes the publication itself held, compared whole.
    BytesInHand,
}

/// What a publication did at the destination, proven, never guessed:
/// the one verdict the three write routes converge on, and the counts
/// the settlement snapshot publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThePublication {
    /// The write went in where an accredited create-if-absent
    /// condition proved the destination free: the server itself
    /// refused any racer.
    WrittenUnderCondition,
    /// The write went in without a proven-free destination, and the
    /// bytes at the destination answered before the verdict stood.
    WrittenVerified { proof: TheContentProof },
    /// The write was refused -- or its acknowledgment was lost -- and
    /// the occupant proved to be exactly the content: a concurrent
    /// publisher, or a write that landed while its answer died.
    /// Nothing rewritten, nothing lost.
    Deduplicated { lost: bool, proof: TheContentProof },
    /// The destination held another content -- a corrupt or foreign
    /// occupant, or nothing at all -- and the good bytes were written
    /// through the normal path: the repair, on evidence, once.
    Repaired { lost: bool },
    // There is no `Unsettled` variant on purpose: a publication whose
    // fate could not be settled is an `Err`, never an outcome to name
    // after the fact -- the caller owns the retry, and the settlement
    // counter says how often the store refused to guess.
}

/// What the occupant of a key is, settled the one honest way the
/// evidence allows. The head's own facts come first -- a length that
/// disagrees with the content's declared length voids every shortcut --
/// the stamp is the shortcut only where the declaration accredits it
/// with every other fact agreeing, and the bytes answer everywhere
/// else: whole when the ceiling makes the read cheap, streamed when it
/// does not. A transport that breaks mid-check is not a verdict about
/// the content, and is not treated as one.
#[derive(Debug)]
pub(crate) enum TheOccupant {
    /// The occupant is exactly the content, proven the named way.
    IsTheContent { proof: TheContentProof },
    /// The occupant is NOT the content -- corrupt, foreign, or merely
    /// shorter or longer than its own key claims. `found` names the
    /// other digest when the evidence read it.
    IsOther { found: Option<ContentDigest> },
    /// The occupant went away between the head and the read: the
    /// concurrent window.
    Gone,
}

/// What the refused direct complete found at the destination:
/// the loser's verdict about the winner, taken with the store's one
/// honest settlement criterion -- bytes where they answer, the
/// accredited stamp where it shortcuts -- and named when nothing can be
/// settled.
pub(crate) enum WinnerVerdict {
    /// The destination holds exactly the declared content: a concurrent
    /// publisher won, or a retry's ack was lost. Dedupe, never rewrite.
    IsTheContent,
    /// The destination holds something else: a corrupt or foreign
    /// object, with the digest of what was found.
    IsCorrupt { found: ContentDigest },
    /// The destination is gone between the refusal and the check.
    Gone,
    /// The store could not settle the question: not a content verdict,
    /// and never treated as one.
    Unverifiable(#[allow(dead_code)] String),
}

/// The digest stamp that this store stamps on each object, or `None`
/// if the object carries no stamp (a pre-existing one from another hand, a leftover
/// that was not yet written conditionally).
fn the_stamp_of(
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
) -> Option<ContentDigest> {
    let name = head
        .metadata()
        .and_then(|items| items.get(DIGEST_METADATA))?
        .to_ascii_lowercase();
    if name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(ContentDigest::sha256(name))
    } else {
        None
    }
}

impl S3BlobStore {
    /// What the occupant of a key is, settled the one honest way the
    /// evidence allows. This is the point where the CAS stakes its
    /// word: what is there may be exactly the content (a legitimate
    /// deduplication, it is not touched) or it may be something else (a
    /// truncated leftover, an object planted from outside, corruption).
    /// The former is proven; the latter **is never presented as
    /// dedupe**: it is repaired by writing the good content through the
    /// normal path.
    ///
    /// The order of the evidence is fixed and single, for every route:
    /// the head's own facts first -- a length that disagrees with the
    /// content's declared length settles the occupant without reading
    /// it --; then the BYTES, and only the bytes: whole when the
    /// publication holds the content and the occupant sits under the
    /// `MAX_WHOLE_VERIFY` ceiling, streamed when it does not. The
    /// metadata stamp the server left is **not** evidence of the
    /// content: it is what the server wrote about the object, not the
    /// hash of the object, and a backend that keeps it across a silent
    /// content change keeps a lie. So a stamp never settles a
    /// collision and never settles an unanswered write: only the bytes
    /// do, and the verdict says so.
    ///
    /// The stamp is still worth writing: a pre-existing object verified
    /// good by its bytes and carrying no stamp is renewed with one
    /// where the declaration accredits it, so the next publication can
    /// read the head and know what to expect. What the stamp may never
    /// do is stand in for the reading.
    pub(crate) async fn the_occupant_verdict(
        &self,
        digest: &ContentDigest,
        head: aws_sdk_s3::operation::head_object::HeadObjectOutput,
        the_length: Option<u64>,
        bytes_in_hand: Option<&[u8]>,
    ) -> Result<TheOccupant, BlobError> {
        let served = head.content_length.map(|length| length.max(0) as u64);
        // The head's length against the content's own length: an
        // occupant of another length is not this content, whatever its
        // bytes say, and it is settled without spending a read.
        if let (Some(expected), Some(served)) = (the_length, served)
            && expected != served
        {
            return Ok(TheOccupant::IsOther { found: None });
        }
        let affordable = |served: Option<u64>| {
            served
                .map(|length| length <= MAX_WHOLE_VERIFY)
                .unwrap_or(false)
        };
        // The bytes answer. Whole when the ceiling makes it cheap,
        // streamed when it does not.
        if let Some(bytes) = bytes_in_hand.filter(|_| affordable(served)) {
            return self.the_bytes_verdict(digest, bytes).await;
        }
        let found = self
            .the_streamed_digest(&self.the_key_of(digest), served)
            .await?;
        Ok(if found == *digest {
            // It is the content, proven by its bytes. Where the
            // declaration accredits the stamp and the occupant carries
            // none -- another hand wrote it well -- the renewal stamps
            // it without moving a byte: the copy onto itself with the
            // REPLACE metadata directive, the only rewrite that does
            // not upload the body again.
            if self.policy.the_digest_stamp().travels() && the_stamp_of(&head).is_none() {
                self.counters.the_copied();
                let key = self.the_key_of(digest);
                self.client
                    .copy_object()
                    .bucket(&self.config.bucket)
                    .key(&key)
                    .copy_source(format!("{}/{}", self.config.bucket, key))
                    .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
                    .set_metadata(Some(S3BlobStore::the_stamp_map(digest)))
                    .send()
                    .await
                    .map_err(|error| Self::unavailable("stamp the verified blob", error))?;
            }
            TheOccupant::IsTheContent {
                proof: TheContentProof::StreamedHash,
            }
        } else {
            TheOccupant::IsOther { found: Some(found) }
        })
    }

    /// The verdict the bytes in hand give about the occupant: one whole
    /// read, one compare. The occupant racing away mid-read is the
    /// concurrent window, not a content verdict.
    async fn the_bytes_verdict(
        &self,
        digest: &ContentDigest,
        bytes_in_hand: &[u8],
    ) -> Result<TheOccupant, BlobError> {
        let occupant = match self.read(digest, None).await {
            Ok(occupant) => occupant,
            Err(BlobError::NotFound) => return Ok(TheOccupant::Gone),
            Err(error) => return Err(error),
        };
        Ok(if occupant.as_slice() == bytes_in_hand {
            TheOccupant::IsTheContent {
                proof: TheContentProof::BytesInHand,
            }
        } else {
            TheOccupant::IsOther {
                found: Some(ContentDigest::of_bytes(&occupant)),
            }
        })
    }

    /// The digest of an object's current bytes, computed over ONE
    /// streamed GET: the transport's own buffers, never the object
    /// whole. A body that ends short or runs long against the length
    /// the head declared is an occupant changing under the check --
    /// instability, not a content verdict -- and is named unavailable:
    /// retryable, never settled blind.
    pub(crate) async fn the_streamed_digest(
        &self,
        key: &str,
        declared_length: Option<u64>,
    ) -> Result<ContentDigest, BlobError> {
        let got = match self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(got) => got,
            Err(error) if is_not_found(&error) => return Err(BlobError::NotFound),
            Err(error) => return Err(Self::unavailable("read the occupant", error)),
        };
        self.read_counters.the_get();
        self.counters.one_more_hasher();
        let mut hasher = Sha256::new();
        let mut streamed = 0u64;
        let mut body = got.body;
        loop {
            match body.try_next().await {
                Ok(Some(chunk)) => {
                    hasher.update(&chunk);
                    streamed += chunk.len() as u64;
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(Self::unavailable("stream the occupant", error));
                }
            }
        }
        if let Some(declared_length) = declared_length
            && streamed != declared_length
        {
            return Err(Self::unavailable(
                "settle the occupant",
                format!(
                    "the occupant changed under the check: the head declared \
                     {declared_length} bytes and the read streamed {streamed}"
                ),
            ));
        }
        Ok(ContentDigest::sha256(hex_of(&hasher.finalize())))
    }

    /// The ONE resolution a refused or acknowledgment-lost write goes
    /// through: look at the destination, settle the occupant with the
    /// honest criterion, and act -- deduplicate what is proven to be
    /// the content, repair once what is proven foreign or gone, and
    /// settle nothing blind. A write whose answer was lost is settled
    /// by the same look: what landed is deduplicated and named, what
    /// did not land is a retryable unknown. The repair future only
    /// runs on evidence; when the occupant cannot be settled, nothing
    /// is rewritten and the caller's staging survives for the retry.
    pub(crate) async fn the_settlement(
        &self,
        digest: &ContentDigest,
        the_length: Option<u64>,
        bytes_in_hand: Option<&[u8]>,
        write: TheWrite,
        repair: impl std::future::Future<Output = Result<(), BlobError>> + Send,
    ) -> Result<ThePublication, BlobError> {
        match write {
            TheWrite::Refused(TheRefusal::Precondition) => self.counters.the_refused_precondition(),
            TheWrite::Refused(TheRefusal::Conflict) => self.counters.the_refused_conflict(),
            TheWrite::AckLost => self.counters.the_refused_lost_ack(),
            TheWrite::Landed { .. } => {}
        }
        let lost = write == TheWrite::AckLost;
        let head = match self.head_key(&self.the_key_of(digest)).await {
            Ok(head) => head,
            Err(error) => {
                // The look itself failed: no verdict about the
                // destination exists, and none is invented.
                self.counters.the_settled_unsettled();
                return Err(error);
            }
        };
        let Some(head) = head else {
            // The destination went away between the refusal and the
            // look: the key is free, and the write is the resolution.
            return repair.await.map(|_| {
                self.counters.the_settled_repaired();
                ThePublication::Repaired { lost }
            });
        };
        match self
            .the_occupant_verdict(digest, head, the_length, bytes_in_hand)
            .await
        {
            Ok(TheOccupant::IsTheContent { proof }) => {
                self.counters.the_settled_deduplicated();
                Ok(ThePublication::Deduplicated { lost, proof })
            }
            // Proven foreign, or proven gone: the good content is
            // written once through the normal path. The CAS authority
            // is the digest of what was sent, never the occupant's.
            Ok(TheOccupant::IsOther { .. } | TheOccupant::Gone) => repair.await.map(|_| {
                self.counters.the_settled_repaired();
                ThePublication::Repaired { lost }
            }),
            // The occupant could not be settled: not a content verdict,
            // never a blind retry, never a dedupe by assumption.
            Err(error) => {
                self.counters.the_settled_unsettled();
                Err(error)
            }
        }
    }

    /// The destination a write just landed on, with no condition to
    /// prove it was free: the bytes answer before the verdict stands.
    /// Where the declaration accredits the stamp -- the shortcut this
    /// store's own verified write just earned -- the head's agreement
    /// is the proof; everywhere else the occupant is read or streamed.
    /// What the bytes prove wrong is repaired once, on evidence; what
    /// cannot be settled is never rewritten blind.
    pub(crate) async fn the_unproven_write_settlement(
        &self,
        digest: &ContentDigest,
        the_length: Option<u64>,
        bytes_in_hand: Option<&[u8]>,
        repair: impl std::future::Future<Output = Result<(), BlobError>> + Send,
    ) -> Result<ThePublication, BlobError> {
        let head = match self.head_key(&self.the_key_of(digest)).await {
            Ok(head) => head,
            Err(error) => {
                self.counters.the_settled_unsettled();
                return Err(error);
            }
        };
        let Some(head) = head else {
            // The write's own destination vanished under it: written
            // again once, on the evidence of the look.
            return repair.await.map(|_| {
                self.counters.the_settled_repaired();
                ThePublication::Repaired { lost: false }
            });
        };
        match self
            .the_occupant_verdict(digest, head, the_length, bytes_in_hand)
            .await
        {
            Ok(TheOccupant::IsTheContent { proof }) => {
                self.counters.the_written_verified();
                Ok(ThePublication::WrittenVerified { proof })
            }
            Ok(TheOccupant::IsOther { .. } | TheOccupant::Gone) => repair.await.map(|_| {
                self.counters.the_settled_repaired();
                ThePublication::Repaired { lost: false }
            }),
            Err(error) => {
                self.counters.the_settled_unsettled();
                Err(error)
            }
        }
    }

    /// The publication whose whole content is in this process: one
    /// write to the CAS key, conditioned where the declaration
    /// accredits, and the one settlement for everything else --
    /// refused, landed without proof, or answered by nobody. The `put`
    /// of the store and the small route's commit both run exactly this,
    /// so there is one publication strategy, not one per caller.
    pub(crate) async fn the_small_publication(
        &self,
        digest: &ContentDigest,
        body: Bytes,
    ) -> Result<ThePublication, BlobError> {
        let the_length = body.len() as u64;
        let conditioned = self.policy.the_create_if_absent().travels();
        let write = match self.conditional_put(digest, body.clone(), true).await {
            Ok(()) if conditioned => TheWrite::Landed { proven_free: true },
            Ok(()) => TheWrite::Landed { proven_free: false },
            Err(ref error) if is_precondition_failed(error) => {
                TheWrite::Refused(the_refusal_of(error))
            }
            Err(_) => TheWrite::AckLost,
        };
        match write {
            TheWrite::Landed { proven_free: true } => {
                self.counters.the_written_under_condition();
                Ok(ThePublication::WrittenUnderCondition)
            }
            TheWrite::Landed { proven_free: false } => {
                let repair = {
                    let digest = digest.clone();
                    let shared = body.clone();
                    async move {
                        self.conditional_put(&digest, shared, false)
                            .await
                            .map_err(|error| Self::unavailable("repair the content", error))
                    }
                };
                self.the_unproven_write_settlement(digest, Some(the_length), Some(&body), repair)
                    .await
            }
            TheWrite::Refused(_) | TheWrite::AckLost => {
                let repair = {
                    let digest = digest.clone();
                    let shared = body.clone();
                    async move {
                        self.conditional_put(&digest, shared, false)
                            .await
                            .map_err(|error| Self::unavailable("repair the content", error))
                    }
                };
                self.the_settlement(digest, Some(the_length), Some(&body), write, repair)
                    .await
            }
        }
    }

    /// The metadata map that stamps an object with its digest.
    pub(crate) fn the_stamp_map(digest: &ContentDigest) -> HashMap<String, String> {
        let mut items = HashMap::new();
        items.insert(DIGEST_METADATA.to_string(), digest.value.clone());
        items
    }

    /// A PUT with the condition that the backend offers. With `only_if_absent`
    /// the server rejects (412) if the key already exists; without it, it is
    /// the usual normal PUT.
    /// In both forms the object goes out stamped with its digest: the
    /// no-overwrite condition is only worth anything if afterwards there is something to prove that
    /// what is there is what was published.
    ///
    /// The body is the bytes themselves: they arrive owned and fly
    /// without a second copy, so whatever reservation names them (the
    /// small session's buffer, the caller's own upload budget) keeps
    /// naming exactly the live bytes -- no duplicate of the content
    /// exists in process while the request is in flight.
    ///
    /// The error travels boxed: the PUT's `SdkError` weighs hundreds of
    /// bytes, and this function is called on the hot path of every
    /// publication (the wide Result would cost more to move than the error
    /// it describes). Whoever only looks at the code (`is_precondition_failed`)
    /// does not even notice.
    async fn conditional_put(
        &self,
        digest: &ContentDigest,
        bytes: Bytes,
        only_if_absent: bool,
    ) -> Result<
        (),
        Box<aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::put_object::PutObjectError>>,
    > {
        self.counters.the_put();
        let checksum = Self::content_md5(&bytes);
        let mut request = self
            .client
            .put_object()
            .bucket(&self.config.bucket)
            .key(self.the_key_of(digest))
            .set_metadata(Some(Self::the_stamp_map(digest)))
            .body(ByteStream::from(bytes));
        // The integrity condition of the body travels only where the
        // declaration accredits it; unaccredited, the commit's digest
        // check remains the honest one.
        if self.policy.the_part_checksum().travels() {
            request = request.content_md5(checksum);
        }
        // The create-if-absent condition travels only where the
        // declaration accredits it. A backend that accepts and IGNORES
        // the condition is invisible to a client that sends it -- the
        // only defense is not to send it, and the CAS semantics of the
        // plain PUT (the key is the digest of the content) keep the
        // publication correct, without accrediting create-if-absent.
        if only_if_absent && self.policy.the_create_if_absent().travels() {
            request = request.if_none_match("*");
        }
        request.send().await.map(|_| ()).map_err(Box::new)
    }
}
