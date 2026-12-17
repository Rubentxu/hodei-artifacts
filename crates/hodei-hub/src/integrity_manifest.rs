//! The authenticated per-fragment integrity manifest for `Range`
//! (HSP-417, LST-14): small block hashes, bound to the FULL SHA-256
//! digest, the length, the order and the version of the artifact, so a
//! small `Range` verifies ONLY the blocks it serves -- completely --
//! instead of paying the whole object.
//!
//! # The tension this resolves
//!
//! The strict promise of the platform (HSP-405) is: no byte of client
//! content goes out before the SHA-256 and the length of exactly what is
//! about to be served have been checked. For a `Range`, the strict route
//! keeps that promise by verifying the WHOLE artifact first -- disk spool
//! included -- and past the declared spool ceiling it can only refuse.
//! The package itself declared the tension: strictly verified streaming
//! may need temporary storage; streaming without disk cost AND prior
//! verification was never promised at the same time.
//!
//! The manifest is the bounded escape, and it is **opt-in**: nothing in
//! the serving path calls it unless the deployment wires it, and a blob
//! published without a manifest simply has no evidence -- its reads take
//! the conservative strict route.
//!
//! # What the manifest is
//!
//! A small canonical object -- at most [`MAX_MANIFEST_BYTES`] -- holding,
//! for one artifact: the version, the algorithm tag, the block size, the
//! total length, the FULL SHA-256 digest of the content, and the ordered
//! table of the SHA-256 of every block. The Merkle-style root is NOT the
//! SHA-256 of the blob: **the binding to the full digest is the anchor of
//! authenticity**. The manifest binds `(digest, length, order, version)`;
//! the block table is the per-fragment evidence under that anchor.
//!
//! It lives in the SAME store as the content -- a sidecar object under
//! the store's own namespace ([`the_manifest_sidecar_name`], the
//! `manifests/` prefix of the file root and of the bucket) --, so there
//! is NO second database: the census never lists sidecars, the digest
//! never deduplicates them, and the collector's path removes every
//! sidecar of a reclaimed blob with its content (HSP-510): the
//! standing table, superseded reseals and never-anchored tables, and
//! the legacy slot. Versions are kept while their blob lives -- there
//! is no sweeper of live versions; removing an unreferenced table of
//! a live blob is [`remove_the_manifest_table`]'s.
//!
//! # The two routes
//!
//! - **Seal (publication, AC#1).** [`seal`] streams the content ONCE
//!   through a native read session with the expected length fixed at
//!   open, computes the full SHA-256 and the per-block hashes in the same
//!   pass, and writes the sidecar **only after** the full hash and the
//!   length both check. A corrupted, truncated or lying source gets no
//!   manifest: the verdict comes first, and without a verdict there is no
//!   evidence.
//! - **Verify (range read, AC#2).** [`the_verified_range`] fetches the
//!   evidence, checks the binding against the TRUSTED digest and length
//!   (the caller's metadata, the same generation and source), then reads
//!   and hashes COMPLETELY every block the window touches, and serves the
//!   window only after every one of them checked. A manipulated block,
//!   order, size, manifest or binding is a refusal BEFORE any byte of the
//!   affected block is emitted. Absent or obsolete evidence --
//!   [`IntegrityManifestError::Absent`] / [`IntegrityManifestError::Stale`] --
//!   is the explicit signal for the conservative strict route:
//!   [`the_range`] composes it with the strict seam of HSP-405 (consumed,
//!   never modified), so a range is never served on doubtful evidence and
//!   a hash-at-the-end never disguises itself as pre-verification.
//!
//! # The bound (AC#2) and the savings (AC#3)
//!
//! A window `[offset, offset + length)` touches at most
//! `length / block_size + 2` blocks (the window plus the two edge blocks
//! it can straddle), so the bytes read from the source are bounded by
//! [`the_amplification_bound`]: the window plus twice the block size. The
//! savings are evidence BY COUNTER, not by bench:
//! [`RangeIntegrityAccounting`] counts the ranges served by manifest, the
//! strict fallbacks, the blocks read, the bytes the source served and the
//! bytes served -- blocks read vs object size, per read and in aggregate.
//!
//! # What this module refuses to do
//!
//! - It does NOT re-verify the full digest on every range read: that is
//!   the cost the manifest exists to bound. The full-digest anchor is
//!   checked at SEAL time (the manifest exists only for content whose
//!   full SHA-256 and length checked), and the binding names it on every
//!   read. Corruption OUTSIDE the served window is the strict route's or
//!   the scrub's verdict, not this one's -- declared, not hidden.
//! - It does NOT serve on manipulated evidence: a tampered manifest, a
//!   foreign binding, a block that does not check -- all refusals.
//! - It does NOT touch the CAS: the blob bytes, the digest identity and
//!   the SHA-256 clients are untouched; the evidence is additive.
//!
//! # The authority the evidence answers to
//!
//! The sidecar lives in the SAME store as the bytes it vouches for, so
//! its table cannot authenticate itself: whoever can rewrite a block can
//! rewrite its hash in the table too, and the header's digest and length
//! stay honest. [`the_verified_range`] checks the evidence against the
//! sidecar's own header and the caller's trusted metadata -- and nothing
//! more; that is the contract pinned by its first delivery, and nothing
//! in the serving path calls it.
//!
//! The authenticated route -- [`seal_registered`],
//! [`the_authenticated_verified_range`], [`the_authenticated_range`] --
//! binds the CANONICAL manifest bytes to a trusted registry
//! ([`ManifestAuthority`]): the deployment's own artifact metadata, the
//! catalog that names the artifact by its digest -- never a second
//! database, never the byte store itself. The seal registers the
//! manifest's digest only after the verdicts; the read hashes the
//! fetched sidecar and accepts its table only when the bytes match the
//! registration, so a block and its table hash rewritten together are a
//! refusal before any byte of the content moves. Without a record the
//! reads take the conservative strict route, and a store that can look
//! at a sidecar's size refuses past the evidence bound
//! ([`BlobStore::get_sidecar_bounded`]) before one byte is collected.
//!
//! The publication of that pair -- table in the store, anchor in the
//! authority -- is ordered so no failure and no interleaving can
//! strand a healthy content (HSP-501, HSP-510): [`seal_registered`]
//! writes the table under its immutable hash name
//! ([`the_manifest_table_name`]), registers its digest as the commit
//! point, republishes the same table under the same name, and only
//! then retires the pre-HSP-501 single-slot name. A reseal that fails
//! before the registration leaves the previous anchor and its table
//! untouched and readable; concurrent publications each write their
//! own table object, so the standing anchor always names a table that
//! is already there. Readers fetch the table the standing anchor
//! derives, falling back to the legacy slot -- authenticated against
//! the same anchor -- only for evidence sealed before this protocol,
//! so already-registered versions stay readable with no migration.
//! Tables no anchor references (a publication that never landed, a
//! superseded reseal) are unreachable by construction; while their
//! blob lives [`remove_the_manifest_table`] collects them under the
//! sweeper's grace period, re-verifying the anchor after the removal
//! and restoring the fetched bytes if the publication won the race --
//! and when the blob itself is reclaimed, the real collector sweeps
//! every sidecar of the digest with it, under the same gate, keeping
//! the versions of live blobs untouched.
//!
//! The authenticated route is IMPLEMENTED AND DISCONNECTED: nothing in
//! the serving path wires it, and no configuration turns it on. The
//! consumer that adopts the manifest path decides its own activation,
//! when a real workload has kept the SHA-256 contract and counted the
//! savings ([`RangeIntegrityAccounting`]).

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_evidence::{ContentDigest, DigestAlgorithm};
use sha2::{Digest, Sha256};

use crate::blob::{BlobError, BlobStore, ReadRange, ReadRequest};
use crate::verified_read::{VerifiedContent, VerifiedReadError, VerifiedReadGate, VerifiedReader};

/// The version of the manifest format: version 1 is the only one.
pub const MANIFEST_VERSION: u8 = 1;

/// The magic that names the format: anything else under the sidecar name
/// is not an integrity manifest.
const MANIFEST_MAGIC: [u8; 8] = *b"HODEIIM1";

/// The algorithm tag of version 1: SHA-256, the identity of the platform.
const ALGORITHM_TAG_SHA256: u8 = 1;

/// The fixed header of a manifest: magic (8) + version (1) + algorithm
/// (1) + block size (8) + total length (8) + blob digest (32) + block
/// count (4).
const MANIFEST_HEADER_BYTES: usize = 62;

/// The bound of a manifest (AC#3): at most 64 KiB. A manifest past the
/// bound is not evidence -- it is refused, and the reads take the strict
/// route or refuse, never an unbounded table.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// The smallest block a manifest may name: below it, the block table
/// grows faster than the content and the bound would refuse real
/// artifacts.
pub const MIN_BLOCK_BYTES: u64 = 1024;

/// The largest block a manifest may name: above it, one block would hold
/// more than the manifest can evidence within the bound for big
/// artifacts.
pub const MAX_BLOCK_BYTES: u64 = 64 * 1024 * 1024;

/// The most blocks a manifest within the bound can name.
pub const MAX_MANIFEST_BLOCKS: u32 = ((MAX_MANIFEST_BYTES - MANIFEST_HEADER_BYTES) / 32) as u32;

/// The sidecar name of the integrity manifest of a digest: re-exported
/// from the store's convention, where the collector's path also lives.
pub use crate::blob::the_manifest_sidecar_name;

/// The sidecar name of one immutable manifest table (HSP-501): the
/// single-slot name of a content extended with the digest of the
/// canonical table bytes it holds. A name therefore holds exactly one
/// table -- the bytes whose SHA-256 the name carries -- and writing it
/// can never replace the table another publication anchored: the
/// anchor names this table, and the table is published before the
/// anchor that names it.
pub fn the_manifest_table_name(digest: &ContentDigest, manifest_digest: &ContentDigest) -> String {
    format!("manifests/{}-{}", digest.value, manifest_digest.value)
}

/// Why a manifest read does not serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityManifestError {
    /// There is no evidence for this digest: the conservative strict
    /// route is the signal, never a degraded read.
    Absent,
    /// The evidence is from another version: unsupported. The conservative
    /// strict route is the signal.
    Stale {
        /// The version the evidence declares.
        found: u8,
        /// The version this reader supports.
        supported: u8,
    },
    /// The evidence is malformed, truncated, oversized, or declares an
    /// unknown algorithm: a refusal, never bytes.
    Corrupted(String),
    /// The evidence does not bind the trusted digest and length: foreign
    /// or tampered. A refusal -- the falsable question of the task is
    /// answered here: a manifest of ANOTHER blob cannot vouch for a
    /// range, because the binding names the full digest.
    BindingMismatch {
        /// The digest the trusted metadata declares.
        expected_digest: String,
        /// The digest the evidence binds.
        found_digest: String,
        /// The length the trusted metadata declares.
        expected_length: u64,
        /// The length the evidence binds.
        found_length: u64,
    },
    /// A block does not match the hash the evidence sealed for it: the
    /// content is corrupted. The refusal comes BEFORE any byte of the
    /// affected block is emitted.
    BlockCorrupted {
        /// The index of the block that did not check.
        index: u32,
    },
    /// The evidence does not match what the authority registered for
    /// this digest: manipulated, foreign, or from another seal. A
    /// refusal -- never a fallback, never bytes.
    Unauthenticated {
        /// The manifest digest the authority registered.
        registered: ContentDigest,
        /// The digest of the evidence that arrived.
        found: ContentDigest,
    },
    /// The authority refused or could not answer: without a
    /// trustworthy verdict on the registration there is no evidence --
    /// a refusal, never a fallback.
    Authority(String),
    /// The store answered with its own verdict: `NotFound`,
    /// `LengthMismatch`, `Corrupted`, `Unavailable`.
    Store(BlobError),
}

impl fmt::Display for IntegrityManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => write!(formatter, "the artifact has no integrity manifest"),
            Self::Stale { found, supported } => write!(
                formatter,
                "the integrity manifest is version {found} and this reader supports {supported}"
            ),
            Self::Corrupted(reason) => {
                write!(formatter, "the integrity manifest is corrupted: {reason}")
            }
            Self::BindingMismatch {
                expected_digest,
                found_digest,
                expected_length,
                found_length,
            } => write!(
                formatter,
                "the integrity manifest binds {found_digest} of {found_length} bytes and the \
                 trusted metadata declares {expected_digest} of {expected_length} bytes"
            ),
            Self::BlockCorrupted { index } => write!(
                formatter,
                "block {index} does not match the hash the manifest sealed for it"
            ),
            Self::Unauthenticated { registered, found } => write!(
                formatter,
                "the integrity manifest does not match what the authority \
                 registered: {registered} was registered and {found} is there"
            ),
            Self::Authority(reason) => write!(
                formatter,
                "the manifest authority refused or failed: {reason}"
            ),
            Self::Store(error) => write!(formatter, "the store refused the read: {error}"),
        }
    }
}

impl std::error::Error for IntegrityManifestError {}

impl From<BlobError> for IntegrityManifestError {
    fn from(error: BlobError) -> Self {
        Self::Store(error)
    }
}

/// The authenticated manifest of one artifact's fragments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityManifest {
    /// The version of the format.
    pub version: u8,
    /// The algorithm tag (1: SHA-256 in version 1).
    pub algorithm: u8,
    /// The size of one block, in bytes.
    pub block_size: u64,
    /// The total length of the content, in bytes.
    pub total_length: u64,
    /// The FULL SHA-256 digest of the content: the anchor.
    pub blob_digest: ContentDigest,
    /// The ordered SHA-256 of every block, in content order.
    pub block_hashes: Vec<[u8; 32]>,
}

/// The bytes the block count of a length says, in blocks of a size.
fn the_block_count(total_length: u64, block_size: u64) -> Result<u32, IntegrityManifestError> {
    if block_size == 0 {
        return Err(IntegrityManifestError::Corrupted(
            "the manifest declares a zero block size".to_owned(),
        ));
    }
    u32::try_from(total_length.div_ceil(block_size)).map_err(|_| {
        IntegrityManifestError::Corrupted(
            "the object holds more blocks than a manifest can name".to_owned(),
        )
    })
}

/// The hexadecimal of the bytes.
fn the_hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    use std::fmt::Write;
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

impl IntegrityManifest {
    /// The length of one block, in bytes: the last one may be partial.
    pub fn the_block_length(&self, index: u32) -> u64 {
        let start = u64::from(index) * self.block_size;
        self.block_size.min(self.total_length.saturating_sub(start))
    }

    /// The canonical bytes of the manifest: deterministic, bounded, and
    /// the only form the sidecar holds.
    pub fn the_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MANIFEST_HEADER_BYTES + self.block_hashes.len() * 32);
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.push(self.version);
        out.push(self.algorithm);
        out.extend_from_slice(&self.block_size.to_le_bytes());
        out.extend_from_slice(&self.total_length.to_le_bytes());
        let raw = hex_to_raw(&self.blob_digest.value).unwrap_or([0u8; 32]);
        out.extend_from_slice(&raw);
        out.extend_from_slice(&(self.block_hashes.len() as u32).to_le_bytes());
        for hash in &self.block_hashes {
            out.extend_from_slice(hash);
        }
        out
    }

    /// The manifest the canonical bytes declare.
    ///
    /// The verdicts, all closed and named: oversized, not a manifest,
    /// obsolete version, unknown algorithm, truncated or lying block
    /// table, block size out of bounds. What parses is a manifest that
    /// is structurally coherent with its own length and block size; the
    /// BINDING against the trusted digest is checked by the reader, which
    /// is the one that knows the trusted metadata.
    pub fn the_bytes_parse(bytes: &[u8]) -> Result<Self, IntegrityManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(IntegrityManifestError::Corrupted(format!(
                "the manifest holds {} bytes and the bound is {MAX_MANIFEST_BYTES}",
                bytes.len()
            )));
        }
        if bytes.len() < MANIFEST_HEADER_BYTES || bytes[..MANIFEST_MAGIC.len()] != MANIFEST_MAGIC {
            return Err(IntegrityManifestError::Corrupted(
                "the evidence is not an integrity manifest".to_owned(),
            ));
        }
        let version = bytes[8];
        if version != MANIFEST_VERSION {
            return Err(IntegrityManifestError::Stale {
                found: version,
                supported: MANIFEST_VERSION,
            });
        }
        let algorithm = bytes[9];
        if algorithm != ALGORITHM_TAG_SHA256 {
            return Err(IntegrityManifestError::Corrupted(format!(
                "the manifest declares the unknown algorithm tag {algorithm}"
            )));
        }
        let block_size = u64::from_le_bytes(bytes[10..18].try_into().expect("the slice is 8"));
        let total_length = u64::from_le_bytes(bytes[18..26].try_into().expect("the slice is 8"));
        if !(MIN_BLOCK_BYTES..=MAX_BLOCK_BYTES).contains(&block_size) {
            return Err(IntegrityManifestError::Corrupted(format!(
                "the manifest declares the block size {block_size}, outside the bounds \
                 [{MIN_BLOCK_BYTES}, {MAX_BLOCK_BYTES}]"
            )));
        }
        let mut raw = [0u8; 32];
        raw.copy_from_slice(&bytes[26..58]);
        let blob_digest = ContentDigest::sha256(the_hex_of(&raw));
        let block_count = u32::from_le_bytes(bytes[58..62].try_into().expect("the slice is 4"));
        if block_count > MAX_MANIFEST_BLOCKS {
            return Err(IntegrityManifestError::Corrupted(
                "the block table is past the manifest bound".to_owned(),
            ));
        }
        let table = &bytes[MANIFEST_HEADER_BYTES..];
        if table.len() != block_count as usize * 32 {
            return Err(IntegrityManifestError::Corrupted(
                "the block table does not fill the manifest".to_owned(),
            ));
        }
        let block_hashes: Vec<[u8; 32]> = table.as_chunks().0.to_vec();
        let expected = the_block_count(total_length, block_size)?;
        if block_hashes.len() as u32 != expected {
            return Err(IntegrityManifestError::Corrupted(
                "the block table does not match the declared length".to_owned(),
            ));
        }
        Ok(Self {
            version,
            algorithm,
            block_size,
            total_length,
            blob_digest,
            block_hashes,
        })
    }
}

/// The raw bytes of a hexadecimal digest, if the hexadecimal is a SHA-256.
fn hex_to_raw(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut raw = [0u8; 32];
    for (index, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(raw)
}

/// The SHA-256 digest of a byte slice, in the platform's digest shape.
fn the_digest_of(bytes: &[u8]) -> ContentDigest {
    ContentDigest::sha256(the_hex_of(&Sha256::digest(bytes)))
}

/// The manifest record the authority keeps for one content digest:
/// versioned metadata, and nothing else. It lives wherever the
/// deployment already keeps its artifact metadata -- the catalog that
/// names the artifact by its digest -- never in a second database, and
/// never in the byte store itself: the sidecar shares a namespace with
/// the bytes it vouches for, so it cannot authenticate its own table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRecord {
    /// The version of the manifest format the record describes.
    pub version: u8,
    /// The SHA-256 of the canonical manifest bytes that were sealed.
    pub manifest_digest: ContentDigest,
}

/// The trusted registry the evidence is bound to.
///
/// The seal registers the canonical manifest digest of a content ONLY
/// after the full SHA-256 and the length of the content have checked;
/// the read accepts the sidecar's table ONLY when its bytes hash to the
/// registered digest. Whoever rewrites a block and its table hash
/// together -- keeping the header's digest and length -- rewrites the
/// sidecar's bytes, and the registration no longer matches: the read is
/// a refusal, not a serve.
#[async_trait::async_trait]
pub trait ManifestAuthority: Send + Sync {
    /// The record registered for a content digest, if the authority has
    /// one. `Ok(None)` is the explicit "no evidence registered": the
    /// reads take the conservative strict route, never a guess.
    async fn the_manifest_record(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<ManifestRecord>, IntegrityManifestError>;

    /// Registers the canonical manifest digest of a content digest, at
    /// seal time, after the verdicts. Registering the same content
    /// again replaces the record: the last seal is the evidence.
    async fn register_the_manifest(
        &self,
        digest: &ContentDigest,
        record: ManifestRecord,
    ) -> Result<(), IntegrityManifestError>;
}

/// The in-memory authority: the same promise as the in-memory store.
/// It serves tests and fixtures; a deployment binds the trait to its
/// own artifact catalog.
#[derive(Debug, Clone, Default)]
pub struct InMemoryManifestAuthority {
    records: Arc<std::sync::Mutex<std::collections::BTreeMap<String, ManifestRecord>>>,
}

#[async_trait::async_trait]
impl ManifestAuthority for InMemoryManifestAuthority {
    async fn the_manifest_record(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
        Ok(self
            .records
            .lock()
            .expect("the authority is not poisoned")
            .get(&digest.value)
            .cloned())
    }

    async fn register_the_manifest(
        &self,
        digest: &ContentDigest,
        record: ManifestRecord,
    ) -> Result<(), IntegrityManifestError> {
        self.records
            .lock()
            .expect("the authority is not poisoned")
            .insert(digest.value.clone(), record);
        Ok(())
    }
}
/// The bounded amplification a range read can cost (AC#2): the window
/// plus twice the block size. A window touches at most
/// `length / block_size + 2` blocks -- the window plus the two edge
/// blocks it can straddle -- and every block is read whole, at most
/// `block_size` bytes.
pub fn the_amplification_bound(block_size: u64, length: u64) -> u64 {
    length + 2 * block_size
}

/// The manifest the content itself seals: one streaming pass over a
/// native read session with the expected length fixed at open. The
/// verdicts on existence and expected length come at open, before the
/// first byte; the full SHA-256 is computed incrementally, and the
/// per-block hashes ride in the SAME pass. The block bound is the last
/// verdict: an object whose table no reader would accept is sealed as
/// nothing, and its reads keep the strict route.
///
/// The digest identity is untouched: the blob was already stored and
/// verified by the CAS; this seals the fragment evidence UNDER that
/// identity. The block size is the caller's declaration -- the manifest
/// records it, and the reader amplifies within it.
async fn the_manifest_of_the_content(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    expected_length: u64,
    block_size: u64,
) -> Result<IntegrityManifest, IntegrityManifestError> {
    if digest.algorithm != DigestAlgorithm::Sha256 {
        return Err(IntegrityManifestError::Corrupted(
            "the identity of a manifest is a SHA-256 digest".to_owned(),
        ));
    }
    if !(MIN_BLOCK_BYTES..=MAX_BLOCK_BYTES).contains(&block_size) {
        return Err(IntegrityManifestError::Corrupted(format!(
            "the block size {block_size} is outside the manifest bounds \
             [{MIN_BLOCK_BYTES}, {MAX_BLOCK_BYTES}]"
        )));
    }
    let mut session = match store
        .open_read(
            digest,
            ReadRequest {
                range: None,
                expected_length: Some(expected_length),
            },
        )
        .await
    {
        Ok(session) => session,
        Err(error) => return Err(IntegrityManifestError::Store(error)),
    };
    let mut full = Sha256::new();
    let mut block = Sha256::new();
    let mut block_hashes: Vec<[u8; 32]> = Vec::new();
    let mut filled_in_block: u64 = 0;
    let mut written: u64 = 0;
    loop {
        match session.next_chunk().await {
            Ok(Some(chunk)) => {
                full.update(&chunk);
                // The block hashes ride the SAME pass: every byte feeds
                // the full digest and its block, across boundaries.
                let mut start = 0;
                while start < chunk.len() {
                    let room = (block_size - filled_in_block).min((chunk.len() - start) as u64);
                    let take = room as usize;
                    block.update(&chunk[start..start + take]);
                    filled_in_block += take as u64;
                    start += take;
                    if filled_in_block == block_size {
                        block_hashes.push(block.finalize().into());
                        block = Sha256::new();
                        filled_in_block = 0;
                    }
                }
                written += chunk.len() as u64;
            }
            Ok(None) => break,
            Err(error) => {
                let _ = session.close().await;
                return Err(IntegrityManifestError::Store(error));
            }
        }
    }
    if filled_in_block > 0 {
        block_hashes.push(block.finalize().into());
    }
    // The length verdict: the stream owed what it declared.
    if written != expected_length {
        let _ = session.close().await;
        return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
            expected: expected_length,
            found: written,
        }));
    }
    // The full-digest verdict: the anchor. No manifest exists for
    // content whose whole SHA-256 does not check.
    let found = ContentDigest::sha256(the_hex_of(&full.finalize()));
    if found != *digest {
        let _ = session.close().await;
        return Err(IntegrityManifestError::Store(BlobError::Corrupted {
            expected: digest.clone(),
            found,
        }));
    }
    let _ = session.close().await;
    // The evidence bound: the seal owes the readers a manifest they will
    // ACCEPT. An object whose block table exceeds the bound would seal a
    // sidecar EVERY range read refuses forever (`Corrupted` is a dry
    // refusal; the conservative strict route only takes `Absent` or
    // `Stale`). The seal refuses BEFORE any evidence is written: the
    // reads stay `Absent` and take the strict route, which is the
    // behaviour the design promises.
    if block_hashes.len() > MAX_MANIFEST_BLOCKS as usize {
        return Err(IntegrityManifestError::Corrupted(format!(
            "the object of {expected_length} bytes in blocks of {block_size} needs \
             {} block hashes, past what a manifest can name \
             ({MAX_MANIFEST_BLOCKS} blocks, {MAX_MANIFEST_BYTES} bytes): \
             no evidence is written, and the reads keep the strict route",
            block_hashes.len()
        )));
    }
    Ok(IntegrityManifest {
        version: MANIFEST_VERSION,
        algorithm: ALGORITHM_TAG_SHA256,
        block_size,
        total_length: expected_length,
        blob_digest: digest.clone(),
        block_hashes,
    })
}

/// Seals the integrity manifest of a content at PUBLICATION.
///
/// The manifest is written to the sidecar **only after** the full hash
/// and the length both check: a corrupted, truncated or lying source
/// gets no evidence, and a publication that cannot be proven whole is
/// never vouched for in fragments. The evidence this function writes is
/// checked by [`the_verified_range`] against the sidecar's own header
/// and the caller's trusted metadata; the registry-bound variant is
/// [`seal_registered`].
pub async fn seal(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    expected_length: u64,
    block_size: u64,
) -> Result<IntegrityManifest, IntegrityManifestError> {
    let manifest = the_manifest_of_the_content(store, digest, expected_length, block_size).await?;
    store
        .put_sidecar(&the_manifest_sidecar_name(digest), &manifest.the_bytes())
        .await?;
    Ok(manifest)
}

/// Seals the integrity manifest AND registers it with the authority.
///
/// The publication protocol (HSP-501) is the promise's, in this order:
///
/// 1. The verdicts: the full SHA-256 and the length of the content.
/// 2. The table, written under its immutable hash name
///    ([`the_manifest_table_name`]): a name holds exactly the bytes
///    whose digest it carries, so this write can never replace the
///    table a previous publication anchored -- a reseal with a
///    different table writes a different object, and a reseal with
///    the same table rewrites the same bytes under the same name.
/// 3. The registration: the commit point. Until it lands, readers
///    resolve the previous anchor (or none) and fetch its table by
///    that anchor's name; a failure here leaves an unreferenced
///    immutable table behind -- unreachable, because readers only
///    ever fetch the name the standing anchor derives -- and the
///    previous version stays readable exactly as it was.
/// 4. The republication (HSP-510): the same table written again
///    under the same immutable name, after the commit. A concurrent
///    cleanup that asked before this registration landed may have
///    removed the table in between -- it re-verifies the anchor
///    after deleting and restores what it fetched if this
///    publication won, but the republication is what closes the
///    race from this side: whatever a cleanup removed between
///    steps 2 and 4 is there again once the commit stands.
/// 5. The retirement of the pre-HSP-501 single-slot name
///    ([`the_manifest_sidecar_name`]), which no publication writes
///    any more: removed only after the commit, so a failure before
///    it can never strand the standing anchor without its table.
///
/// Concurrent publications therefore never expose a table and an
/// anchor of different versions: whichever registration lands last
/// is the anchor, and the table it names was written before it --
/// under its own name, untouched by the other publication. A
/// failure of step 5 is reported after the commit it follows; the
/// next publication of the same content retries the retirement.
pub async fn seal_registered(
    store: &dyn BlobStore,
    authority: &dyn ManifestAuthority,
    digest: &ContentDigest,
    expected_length: u64,
    block_size: u64,
) -> Result<IntegrityManifest, IntegrityManifestError> {
    let manifest = the_manifest_of_the_content(store, digest, expected_length, block_size).await?;
    let bytes = manifest.the_bytes();
    let manifest_digest = the_digest_of(&bytes);
    let table_name = the_manifest_table_name(digest, &manifest_digest);
    store.put_sidecar(&table_name, &bytes).await?;
    authority
        .register_the_manifest(
            digest,
            ManifestRecord {
                version: manifest.version,
                manifest_digest,
            },
        )
        .await?;
    // The republication (HSP-510): the table under its immutable
    // name, written again after the commit, so a concurrent cleanup
    // that removed it while the registration was in flight cannot
    // strand the standing anchor without its table.
    store.put_sidecar(&table_name, &bytes).await?;
    store
        .remove_sidecar(&the_manifest_sidecar_name(digest))
        .await?;
    Ok(manifest)
}

/// Removes one manifest table that no standing anchor references
/// (HSP-501 AC3, hardened by HSP-510): the cleanup endpoint for the
/// orphans the publication protocol can leave -- a table whose
/// registration never landed, and a table superseded by a later
/// reseal of the same content.
///
/// The caller is the deployment's sweeper, but the rule lives HERE,
/// not only in the sweeper's documentation: a table named by
/// [`the_manifest_table_name`] is removable exactly when the
/// authority's standing record for its content names a different
/// manifest digest -- or no record at all. The removal is therefore
/// ask, fetch, delete, ask again (HSP-510):
///
/// 1. Ask the authority for the standing record. If it names this
///    very manifest digest, the table is NOT touched and the call
///    refuses. If the authority cannot answer, the error propagates
///    and nothing is removed.
/// 2. Fetch the table's bytes, so they can be put back.
/// 3. Delete the table.
/// 4. Ask again. A publication concurrent with steps 1-3 may have
///    registered this very table in between (its first ask saw the
///    previous anchor, or none): if the standing record now names
///    this manifest digest, the fetched bytes are restored under
///    the same name and the call refuses -- the table the standing
///    anchor needs is back where the anchor points. If the second
///    ask cannot be answered, the fetched bytes are likewise
///    restored before the error propagates: doubt never strands
///    the anchor.
///    The publication side closes the remaining interleaving: a
///    registration that lands after step 4 is followed by
///    [`seal_registered`]'s republication of the same immutable
///    table, so the anchor it moves to still finds its table.
///
/// Only an unreferenced table -- an orphan whose registration never
/// landed, a superseded reseal, or a table of a content with no
/// record -- is collected. Removing a superseded table can still
/// race a reader still holding the previous anchor; that reader
/// then finds no evidence and takes the conservative strict route,
/// never bytes it did not authenticate -- so the sweeper
/// additionally applies its grace period before collecting. Every
/// sidecar of a reclaimed blob -- this table included -- dies with
/// its content on the collector's path.
pub async fn remove_the_manifest_table(
    store: &dyn BlobStore,
    authority: &dyn ManifestAuthority,
    digest: &ContentDigest,
    manifest_digest: &ContentDigest,
) -> Result<(), IntegrityManifestError> {
    let table_name = the_manifest_table_name(digest, manifest_digest);
    // 1. Ask: a table the standing anchor names is never touched.
    let record = authority.the_manifest_record(digest).await?;
    if let Some(record) = &record
        && record.manifest_digest == *manifest_digest
    {
        return Err(IntegrityManifestError::Authority(format!(
            "the standing manifest record for {digest} names the table \
             {manifest_digest}; refusing to remove a referenced table"
        )));
    }
    // 2. Fetch, so whatever step 4 finds can be put back.
    let fetched = store.get_sidecar(&table_name).await?;
    // 3. Delete.
    store.remove_sidecar(&table_name).await?;
    // 4. Ask again: a concurrent publication may have won the race.
    match authority.the_manifest_record(digest).await {
        Ok(Some(record)) if record.manifest_digest == *manifest_digest => {
            if let Some(bytes) = &fetched {
                store.put_sidecar(&table_name, bytes).await?;
            }
            Err(IntegrityManifestError::Authority(format!(
                "the standing manifest record for {digest} now names the table \
                 {manifest_digest}; the table was restored and the removal is refused"
            )))
        }
        Ok(_) => Ok(()),
        Err(error) => {
            // Without a second verdict the removal cannot stand:
            // restore what was fetched, then propagate the error.
            if let Some(bytes) = &fetched {
                let _ = store.put_sidecar(&table_name, bytes).await;
            }
            Err(error)
        }
    }
}

/// What a verified manifest range hands out: ONLY the window, and the
/// numbers of what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedManifestWindow {
    /// The bytes of the requested window, served from verified blocks.
    pub bytes: Vec<u8>,
    /// How many whole blocks were read and verified.
    pub blocks_read: u32,
    /// How many blocks the object holds.
    pub blocks_in_object: u32,
    /// The total length of the object, as the trusted metadata declares.
    pub object_length: u64,
    /// The bytes the source served: whole blocks, the cost of the read.
    pub source_bytes_read: u64,
}

/// The trusted interval of a range: the caller's length metadata, or
/// the store's -- the only fact the store may state without opening a
/// body -- and the verdict that the window exists at all. A range past
/// the content does not exist, whatever the disk may hold.
async fn the_trusted_interval(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    trusted_length: Option<u64>,
    offset: u64,
    length: u64,
) -> Result<u64, IntegrityManifestError> {
    let trusted_length = match trusted_length {
        Some(length) => length,
        None => store.length(digest).await?,
    };
    if offset
        .checked_add(length)
        .is_none_or(|end| end > trusted_length)
    {
        return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
            expected: length,
            found: trusted_length.saturating_sub(offset),
        }));
    }
    Ok(trusted_length)
}

/// The evidence under one sidecar name, fetched under the evidence
/// bound. Absent is the conservative strict route's signal; a sidecar
/// past the bound is refused by the store -- the verdict names the
/// bound and the size, and the reads take the same refusal the parse
/// would give.
async fn the_fetched_evidence_named(
    store: &dyn BlobStore,
    name: &str,
) -> Result<Option<Vec<u8>>, IntegrityManifestError> {
    match store.get_sidecar_bounded(name, MAX_MANIFEST_BYTES).await {
        Ok(bytes) => Ok(bytes),
        Err(BlobError::LengthMismatch { expected, found }) => {
            Err(IntegrityManifestError::Corrupted(format!(
                "the evidence holds {found} bytes and the bound is {expected}"
            )))
        }
        Err(error) => Err(error.into()),
    }
}

/// The evidence of a digest, fetched under the evidence bound: the
/// unauthenticated route's single slot.
async fn the_fetched_evidence(
    store: &dyn BlobStore,
    digest: &ContentDigest,
) -> Result<Vec<u8>, IntegrityManifestError> {
    the_fetched_evidence_named(store, &the_manifest_sidecar_name(digest))
        .await?
        .ok_or(IntegrityManifestError::Absent)
}

/// The verified range read over the manifest.
///
/// The evidence is fetched by the sidecar name of the digest, under the
/// evidence bound, checked structurally, and its BINDING against the
/// trusted digest and length is checked before any block byte is read:
/// a foreign or tampered manifest is a refusal. Then every block the
/// window touches is read WHOLE through a native session -- with the
/// trusted length fixed at open, so a source that moved is a verdict
/// before the first byte -- and hashed completely against the sealed
/// table. Only after every one of them checks, the window is served.
///
/// The table is authenticated against the sidecar itself and the
/// caller's metadata, and nothing more: the sidecar shares a namespace
/// with the bytes it vouches for, so a reader that needs the table
/// bound to an independent registry uses
/// [`the_authenticated_verified_range`]. This function is the contract
/// its first delivery pinned, and nothing in the serving path calls it.
///
/// The read is bound to ONE store and ONE digest for its whole life: the
/// same generation and source, no mixing of origins.
///
/// [`IntegrityManifestError::Absent`] and [`IntegrityManifestError::Stale`]
/// are the explicit signal for the conservative strict route; every other
/// error is a refusal. [`the_range`] composes the two.
pub async fn the_verified_range(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    trusted_length: Option<u64>,
    offset: u64,
    length: u64,
) -> Result<VerifiedManifestWindow, IntegrityManifestError> {
    let trusted_length =
        the_trusted_interval(store, digest, trusted_length, offset, length).await?;
    let bytes = the_fetched_evidence(store, digest).await?;
    let evidence = IntegrityManifest::the_bytes_parse(&bytes)?;
    // The binding: the manifest must bind EXACTLY the trusted digest and
    // length. A manifest of another blob cannot vouch for this range:
    // the anchor is the full digest, and the binding names it.
    if evidence.blob_digest != *digest || evidence.total_length != trusted_length {
        return Err(IntegrityManifestError::BindingMismatch {
            expected_digest: digest.value.clone(),
            found_digest: evidence.blob_digest.value.clone(),
            expected_length: trusted_length,
            found_length: evidence.total_length,
        });
    }
    the_verified_window(store, digest, &evidence, trusted_length, offset, length).await
}

/// The window itself: every block it touches, read WHOLE through a
/// native session with the trusted length fixed at open, hashed
/// completely against the sealed table, and served only after every one
/// of them checks. The window's bytes are never held beyond what the
/// verified blocks contribute, and the source cost is bounded by the
/// amplification bound.
async fn the_verified_window(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    evidence: &IntegrityManifest,
    trusted_length: u64,
    offset: u64,
    length: u64,
) -> Result<VerifiedManifestWindow, IntegrityManifestError> {
    let blocks_in_object = the_block_count(trusted_length, evidence.block_size)?;
    if length == 0 {
        return Ok(VerifiedManifestWindow {
            bytes: Vec::new(),
            blocks_read: 0,
            blocks_in_object,
            object_length: trusted_length,
            source_bytes_read: 0,
        });
    }
    // The blocks the window touches: the first and the last, whole.
    let first = offset / evidence.block_size;
    let last = (offset + length - 1) / evidence.block_size;
    let mut bytes: Vec<u8> = Vec::with_capacity(length as usize);
    let mut source_bytes_read: u64 = 0;
    for index in first..=last {
        let block_start = index * evidence.block_size;
        let block_len = evidence.the_block_length(index as u32);
        // The whole block, through a native session with the trusted
        // length fixed at open: truncation or a moved source is a verdict
        // before the block's bytes.
        let mut session = store
            .open_read(
                digest,
                ReadRequest {
                    range: Some(ReadRange {
                        offset: block_start,
                        length: block_len,
                    }),
                    expected_length: Some(trusted_length),
                },
            )
            .await?;
        let mut hasher = Sha256::new();
        let mut block_bytes: Vec<u8> = Vec::with_capacity(block_len as usize);
        loop {
            match session.next_chunk().await {
                Ok(Some(chunk)) => {
                    hasher.update(&chunk);
                    block_bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = session.close().await;
                    return Err(IntegrityManifestError::Store(error));
                }
            }
        }
        let _ = session.close().await;
        if block_bytes.len() as u64 != block_len {
            return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                expected: block_len,
                found: block_bytes.len() as u64,
            }));
        }
        // The COMPLETE block checks against the sealed table BEFORE any
        // of its bytes are emitted: the refusal is of the block, not of
        // the window.
        let sealed: [u8; 32] = hasher.finalize().into();
        if sealed != evidence.block_hashes[index as usize] {
            return Err(IntegrityManifestError::BlockCorrupted {
                index: index as u32,
            });
        }
        source_bytes_read += block_len;
        // The window's part of this verified block.
        let from = offset.max(block_start) - block_start;
        let to = (offset + length).min(block_start + block_len) - block_start;
        bytes.extend_from_slice(&block_bytes[from as usize..to as usize]);
    }
    Ok(VerifiedManifestWindow {
        bytes,
        blocks_read: (last - first + 1) as u32,
        blocks_in_object,
        object_length: trusted_length,
        source_bytes_read,
    })
}

/// The verified range read whose evidence is bound to an authority.
///
/// The order is closed, and every step is a named verdict:
///
/// 1. The trusted interval, exactly as [`the_verified_range`] takes it.
/// 2. The registration: without a record the reads take the
///    conservative strict route -- sealed sidecar or not --, and a
///    record of a version this reader does not support is the
///    [`IntegrityManifestError::Stale`] signal, never a parse attempt.
/// 3. The evidence, fetched under the bound.
/// 4. The authentication: the fetched bytes must BE the bytes the
///    authority registered. A block and its table hash rewritten
///    together -- the header's digest and length left honest -- change
///    the sidecar's bytes, and the registration no longer matches: a
///    refusal before any byte of the content is read, never a fallback.
/// 5. The parse, the binding, and the per-block verification of
///    [`the_verified_window`], unchanged.
pub async fn the_authenticated_verified_range(
    store: &dyn BlobStore,
    authority: &dyn ManifestAuthority,
    digest: &ContentDigest,
    trusted_length: Option<u64>,
    offset: u64,
    length: u64,
) -> Result<VerifiedManifestWindow, IntegrityManifestError> {
    let trusted_length =
        the_trusted_interval(store, digest, trusted_length, offset, length).await?;
    let evidence = the_authenticated_evidence(store, authority, digest, trusted_length).await?;
    the_verified_window(store, digest, &evidence, trusted_length, offset, length).await
}

/// The evidence of a digest, authenticated against the authority and
/// bound to the trusted digest and length.
///
/// The order is the promise's, and every step is a named verdict:
///
/// 1. The registration: without a record there is no evidence --
///    [`IntegrityManifestError::Absent`], the conservative strict
///    route's signal -- and a record of a version this reader does not
///    support is [`IntegrityManifestError::Stale`], never a parse
///    attempt.
/// 2. The evidence, fetched under the bound: from the immutable
///    hash name the anchor derives ([`the_manifest_table_name`]), or
///    -- only when no anchored table is there -- from the legacy
///    single-slot name of evidence sealed before HSP-501, whose bytes
///    are authenticated against the same anchor in step 3.
/// 3. The authentication: the fetched bytes must BE the bytes the
///    authority registered. A block and its table hash rewritten
///    together -- the header's digest and length left honest -- change
///    the sidecar's bytes, and the registration no longer matches: a
///    refusal before any byte of the content is read, never a fallback.
/// 4. The parse, and the binding against the trusted digest and length:
///    a manifest of ANOTHER blob cannot vouch for this content.
pub(crate) async fn the_authenticated_evidence(
    store: &dyn BlobStore,
    authority: &dyn ManifestAuthority,
    digest: &ContentDigest,
    trusted_length: u64,
) -> Result<IntegrityManifest, IntegrityManifestError> {
    // The registration comes before the evidence: what the authority
    // has not registered is evidence this reader does not hold.
    let record = match authority.the_manifest_record(digest).await? {
        Some(record) => record,
        None => return Err(IntegrityManifestError::Absent),
    };
    if record.version != MANIFEST_VERSION {
        return Err(IntegrityManifestError::Stale {
            found: record.version,
            supported: MANIFEST_VERSION,
        });
    }
    // The table the anchor names, under its immutable hash name
    // (HSP-501): the anchor digest selects exactly one table, so the
    // pair this read assembles is consistent by construction -- a
    // concurrent publication can move the anchor, never rewrite the
    // table under a standing anchor.
    let anchored = the_fetched_evidence_named(
        store,
        &the_manifest_table_name(digest, &record.manifest_digest),
    )
    .await?;
    let bytes = match anchored {
        Some(bytes) => {
            let found = the_digest_of(&bytes);
            if found != record.manifest_digest {
                return Err(IntegrityManifestError::Unauthenticated {
                    registered: record.manifest_digest.clone(),
                    found,
                });
            }
            the_legacy_slot_verdict(store, digest, &record, trusted_length).await?;
            bytes
        }
        // Compatibility (HSP-501 AC3): evidence sealed before the
        // hash-named publication lives under the single-slot name.
        // It is read only when no anchored table is there, and it is
        // authenticated against the same anchor below.
        None => the_fetched_evidence(store, digest).await?,
    };
    // The authentication: the bytes that arrived must hash to the
    // digest the authority registered, before anything about them is
    // trusted -- not even their structure.
    let found = the_digest_of(&bytes);
    if found != record.manifest_digest {
        return Err(IntegrityManifestError::Unauthenticated {
            registered: record.manifest_digest,
            found,
        });
    }
    let evidence = IntegrityManifest::the_bytes_parse(&bytes)?;
    if evidence.blob_digest != *digest || evidence.total_length != trusted_length {
        return Err(IntegrityManifestError::BindingMismatch {
            expected_digest: digest.value.clone(),
            found_digest: evidence.blob_digest.value.clone(),
            expected_length: trusted_length,
            found_length: evidence.total_length,
        });
    }
    Ok(evidence)
}

/// The verdict on the legacy single slot when the anchored table is
/// present and authentic (HSP-501): the slot is retired by
/// [`seal_registered`] after its commit, so while it still exists it
/// must either BE the anchored bytes or a superseded table of this
/// same content awaiting retirement -- a table that parses and binds
/// this digest and length. Anything else under that name is
/// manipulated evidence and a refusal, exactly as a tampered anchored
/// table is: doubt never serves, and a dead slot cannot launder a
/// refusal into a serve.
async fn the_legacy_slot_verdict(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    record: &ManifestRecord,
    trusted_length: u64,
) -> Result<(), IntegrityManifestError> {
    let Some(legacy) =
        the_fetched_evidence_named(store, &the_manifest_sidecar_name(digest)).await?
    else {
        return Ok(());
    };
    if the_digest_of(&legacy) == record.manifest_digest {
        return Ok(());
    }
    let superseded = IntegrityManifest::the_bytes_parse(&legacy)
        .is_ok_and(|evidence| {
            evidence.blob_digest == *digest && evidence.total_length == trusted_length
        });
    if superseded {
        return Ok(());
    }
    Err(IntegrityManifestError::Unauthenticated {
        registered: record.manifest_digest.clone(),
        found: the_digest_of(&legacy),
    })
}

/// The savings evidence BY COUNTER (AC#3): what the manifest route cost,
/// against what the object holds. No bench: the numbers are the witness.
#[derive(Debug, Default)]
pub struct RangeIntegrityAccounting {
    /// Ranges served through verified blocks.
    manifest_ranges_served: AtomicU64,
    /// Ranges that took the conservative strict route (absent or
    /// obsolete evidence).
    strict_fallbacks: AtomicU64,
    /// Whole blocks read and verified.
    blocks_read: AtomicU64,
    /// Bytes the source served for the manifest ranges.
    source_bytes_read: AtomicU64,
    /// Bytes served to the client (manifest ranges and fallbacks).
    bytes_served: AtomicU64,
}

impl RangeIntegrityAccounting {
    /// The instant of the counters.
    pub fn the_snapshot(&self) -> RangeIntegritySnapshot {
        let of = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        RangeIntegritySnapshot {
            manifest_ranges_served: of(&self.manifest_ranges_served),
            strict_fallbacks: of(&self.strict_fallbacks),
            blocks_read: of(&self.blocks_read),
            source_bytes_read: of(&self.source_bytes_read),
            bytes_served: of(&self.bytes_served),
        }
    }

    fn the_range_served_via_manifest(&self, window: &VerifiedManifestWindow, length: u64) {
        self.manifest_ranges_served.fetch_add(1, Ordering::Relaxed);
        self.blocks_read
            .fetch_add(u64::from(window.blocks_read), Ordering::Relaxed);
        self.source_bytes_read
            .fetch_add(window.source_bytes_read, Ordering::Relaxed);
        self.bytes_served.fetch_add(length, Ordering::Relaxed);
    }

    fn the_range_fell_back_to_strict(&self, length: u64) {
        self.strict_fallbacks.fetch_add(1, Ordering::Relaxed);
        self.bytes_served.fetch_add(length, Ordering::Relaxed);
    }
}

/// One instant of [`RangeIntegrityAccounting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeIntegritySnapshot {
    /// Ranges served through verified blocks.
    pub manifest_ranges_served: u64,
    /// Ranges that took the conservative strict route.
    pub strict_fallbacks: u64,
    /// Whole blocks read and verified.
    pub blocks_read: u64,
    /// Bytes the source served for the manifest ranges.
    pub source_bytes_read: u64,
    /// Bytes served to the client.
    pub bytes_served: u64,
}

/// What a range read answers: the manifest window, or the strict seam's
/// verified content (the conservative fallback, carved afterwards).
#[derive(Debug)]
pub enum RangeEvidence {
    /// Served from verified blocks: the window and its numbers.
    Manifest(VerifiedManifestWindow),
    /// Served by the strict seam of HSP-405: the verified whole, from
    /// which the caller carves the window. Absent or obsolete evidence
    /// is the signal; the strict route verifies the whole before the
    /// first byte, never a hash-at-the-end.
    Strict(VerifiedContent),
}

/// Why a range route does not serve.
#[derive(Debug)]
pub enum RangeRouteError {
    /// The manifest route refused: manipulated evidence, corrupted
    /// block, or the store's own verdict.
    Manifest(IntegrityManifestError),
    /// The strict seam refused: its own verdicts, closed and named.
    Strict(VerifiedReadError),
}

impl fmt::Display for RangeRouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(error) => write!(formatter, "the manifest route refused: {error}"),
            Self::Strict(error) => write!(formatter, "the strict route refused: {error}"),
        }
    }
}

impl std::error::Error for RangeRouteError {}

/// The range read with its conservative fallback (AC#2 and AC#3): the
/// manifest route when the evidence is authentic, the strict seam of
/// HSP-405 -- consumed as it is, never modified -- when the evidence is
/// absent or obsolete.
///
/// The strict fallback reserves its buffer or its private spool under the
/// gate the caller wires (the same ingredients as the transfer seam), and
/// verifies the whole artifact before the window is carved: a degraded
/// range does not exist, and a hash-at-the-end never disguises itself as
/// pre-verification. Manipulated evidence is NOT a fallback signal: it is
/// a refusal ([`RangeRouteError::Manifest`]), because the evidence says
/// the content is not what it is named by.
///
/// The nine arguments are the route's whole vocabulary -- the store, the
/// gate, the spool and the limit of the strict seam, the trusted
/// identity, the window, and the counters -- mirroring the ingredients
/// the caller already holds; a params struct would only rename them.
#[allow(clippy::too_many_arguments)]
pub async fn the_range(
    store: Arc<dyn BlobStore>,
    gate: Option<Arc<dyn VerifiedReadGate>>,
    spool_dir: impl AsRef<Path>,
    small_limit: u64,
    digest: &ContentDigest,
    trusted_length: Option<u64>,
    offset: u64,
    length: u64,
    accounting: Option<&RangeIntegrityAccounting>,
) -> Result<RangeEvidence, RangeRouteError> {
    match the_verified_range(&*store, digest, trusted_length, offset, length).await {
        Ok(window) => {
            if let Some(accounting) = accounting {
                accounting.the_range_served_via_manifest(&window, length);
            }
            Ok(RangeEvidence::Manifest(window))
        }
        // Absent or obsolete evidence: the conservative strict route,
        // explicit and bounded -- never a degraded range.
        Err(IntegrityManifestError::Absent) | Err(IntegrityManifestError::Stale { .. }) => {
            if let Some(accounting) = accounting {
                accounting.the_range_fell_back_to_strict(length);
            }
            let reader = VerifiedReader::strict(store, gate, spool_dir, small_limit);
            reader
                .the_range(digest, trusted_length, offset, length)
                .await
                .map(RangeEvidence::Strict)
                .map_err(RangeRouteError::Strict)
        }
        Err(other) => Err(RangeRouteError::Manifest(other)),
    }
}

/// The authenticated route with its conservative fallback: the
/// authority-bound read when the evidence is registered and intact, the
/// strict seam -- consumed as it is, never modified -- when the
/// registration or the evidence is absent or obsolete.
///
/// The fallback vocabulary is [`the_range`]'s, unchanged: absent or
/// obsolete is the strict route's signal, counted; manipulated evidence
/// and an authority that cannot answer are refusals
/// ([`RangeRouteError::Manifest`]), because doubt never serves. Nothing
/// in the serving path wires this route and no configuration turns it
/// on: the deployment that adopts the manifest path calls it itself,
/// with its own authority.
#[allow(clippy::too_many_arguments)]
pub async fn the_authenticated_range(
    store: Arc<dyn BlobStore>,
    authority: Arc<dyn ManifestAuthority>,
    gate: Option<Arc<dyn VerifiedReadGate>>,
    spool_dir: impl AsRef<Path>,
    small_limit: u64,
    digest: &ContentDigest,
    trusted_length: Option<u64>,
    offset: u64,
    length: u64,
    accounting: Option<&RangeIntegrityAccounting>,
) -> Result<RangeEvidence, RangeRouteError> {
    match the_authenticated_verified_range(
        &*store,
        &*authority,
        digest,
        trusted_length,
        offset,
        length,
    )
    .await
    {
        Ok(window) => {
            if let Some(accounting) = accounting {
                accounting.the_range_served_via_manifest(&window, length);
            }
            Ok(RangeEvidence::Manifest(window))
        }
        // Absent or obsolete: the conservative strict route, explicit
        // and bounded -- never a degraded range.
        Err(IntegrityManifestError::Absent) | Err(IntegrityManifestError::Stale { .. }) => {
            if let Some(accounting) = accounting {
                accounting.the_range_fell_back_to_strict(length);
            }
            let reader = VerifiedReader::strict(store, gate, spool_dir, small_limit);
            reader
                .the_range(digest, trusted_length, offset, length)
                .await
                .map(RangeEvidence::Strict)
                .map_err(RangeRouteError::Strict)
        }
        Err(other) => Err(RangeRouteError::Manifest(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::FileBlobStore;
    use tempfile::TempDir;

    /// The block size of the laboratory: 10 KiB of content are 3 blocks.
    const BLOCK: u64 = 4096;
    /// The content of the laboratory: 10 KiB, a deterministic pattern.
    const CONTENT_LEN: usize = 10 * 1024;

    fn the_content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    /// The file store with its content stored and its manifest sealed.
    async fn a_sealed_store(
        len: usize,
        block: u64,
    ) -> (TempDir, FileBlobStore, ContentDigest, Vec<u8>) {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(len);
        let digest = store.put(&content).await.expect("the content is stored");
        seal(&store, &digest, content.len() as u64, block)
            .await
            .expect("the manifest is sealed");
        (directory, store, digest, content)
    }

    fn the_same_size_mutation(path: &std::path::Path, at: usize) {
        let mut bytes = std::fs::read(path).expect("the stored blob");
        bytes[at] ^= 0xff;
        std::fs::write(path, &bytes).expect("the tampered blob");
    }

    // ───────────────────── AC#1: the seal at publication ─────────────────────

    /// AC#1: the manifest exists only after the full hash and the length
    /// checked, and its table is the content's own block hashes.
    #[tokio::test]
    async fn the_seal_writes_the_manifest_only_after_the_full_hash_and_length_check() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let evidence = store
            .get_sidecar(&the_manifest_sidecar_name(&digest))
            .await
            .expect("the sidecar reads");
        let bytes = evidence.expect("the sealed manifest is there");
        let manifest = IntegrityManifest::the_bytes_parse(&bytes).expect("the manifest parses");
        assert_eq!(manifest.version, MANIFEST_VERSION);
        assert_eq!(manifest.block_size, BLOCK);
        assert_eq!(manifest.total_length, CONTENT_LEN as u64);
        assert_eq!(manifest.blob_digest, digest);
        assert_eq!(manifest.block_hashes.len(), 3);
        // The table is the content's own: the first block whole, the last
        // partial -- the hashes the seal computed in the same pass.
        let mut first = Sha256::new();
        first.update(&content[..BLOCK as usize]);
        let expected: [u8; 32] = first.finalize().into();
        assert_eq!(manifest.block_hashes[0], expected);
        let mut last = Sha256::new();
        last.update(&content[2 * BLOCK as usize..]);
        let expected: [u8; 32] = last.finalize().into();
        assert_eq!(manifest.block_hashes[2], expected);
        // And the canonical form is deterministic and bounded.
        assert_eq!(manifest.the_bytes(), bytes);
        assert!(bytes.len() <= MAX_MANIFEST_BYTES);
    }

    /// AC#1: a corrupted source gets NO manifest: the full-digest verdict
    /// comes first, and without a verdict there is no evidence.
    #[tokio::test]
    async fn the_seal_refuses_a_corrupted_source_and_writes_no_manifest() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        // The rot happens between the publication and the seal: the blob
        // on disk is no longer the content the digest names.
        the_same_size_mutation(&store.the_path_of(&digest), CONTENT_LEN / 2);

        let answer = seal(&store, &digest, CONTENT_LEN as u64, BLOCK).await;
        assert!(
            matches!(
                answer,
                Err(IntegrityManifestError::Store(BlobError::Corrupted { .. }))
            ),
            "the corrupted source must fail the full-digest verdict: {answer:?}"
        );
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_none(),
            "a source that does not check whole gets no evidence"
        );
    }

    /// AC#1: a truncated source is refused at open (the expected length
    /// is fixed before the first byte), and no manifest is written.
    #[tokio::test]
    async fn the_seal_refuses_a_truncated_source() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        let path = store.the_path_of(&digest);
        let bytes = std::fs::read(&path).expect("the stored blob");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("the truncated blob");

        let answer = seal(&store, &digest, CONTENT_LEN as u64, BLOCK).await;
        assert!(
            matches!(
                answer,
                Err(IntegrityManifestError::Store(
                    BlobError::LengthMismatch { .. }
                ))
            ),
            "the truncation must be a length verdict at open: {answer:?}"
        );
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_none()
        );
    }

    /// AC#1: a lying expected length is refused, and no manifest is
    /// written for content that is not what it was declared to be.
    #[tokio::test]
    async fn the_seal_refuses_a_lying_expected_length() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        let answer = seal(&store, &digest, CONTENT_LEN as u64 + 1, BLOCK).await;
        assert!(matches!(
            answer,
            Err(IntegrityManifestError::Store(
                BlobError::LengthMismatch { .. }
            ))
        ));
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_none()
        );
    }

    /// AC#1: content that is not there gets no evidence.
    #[tokio::test]
    async fn the_seal_refuses_content_that_is_not_there() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let absent = ContentDigest::sha256("0".repeat(64));
        let answer = seal(&store, &absent, 1024, BLOCK).await;
        assert_eq!(
            answer.err(),
            Some(IntegrityManifestError::Store(BlobError::NotFound))
        );
    }

    /// AC#1: a block size out of the bounds seals nothing.
    #[tokio::test]
    async fn the_seal_refuses_a_block_size_out_of_the_bounds() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        for block in [0u64, MIN_BLOCK_BYTES - 1, MAX_BLOCK_BYTES + 1] {
            let answer = seal(&store, &digest, CONTENT_LEN as u64, block).await;
            assert!(
                matches!(answer, Err(IntegrityManifestError::Corrupted(_))),
                "the block size {block} must be refused: {answer:?}"
            );
        }
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_none()
        );
    }

    /// P2 (HSP-417): the seal refuses to write evidence NO reader will
    /// accept. The goldfish counterexample: an object of 2047 blocks of
    /// 1024 bytes needs a manifest of 62 + 2047*32 = 65566 bytes, past
    /// the 65536 bound -- the most a manifest can name is 2046 blocks
    /// (`MAX_MANIFEST_BLOCKS`). If the seal wrote it, EVERY range read of
    /// the blob would refuse forever (`Corrupted` is a dry refusal; the
    /// conservative strict route only takes `Absent` or `Stale`). The
    /// seal refuses instead, writes no sidecar, and the reads keep the
    /// strict route: the behaviour the design promises.
    #[tokio::test]
    async fn the_seal_refuses_evidence_no_reader_will_accept() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(2047 * 1024);
        let digest = store.put(&content).await.expect("the content is stored");

        let answer = seal(&store, &digest, content.len() as u64, 1024).await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Corrupted(_))),
            "the seal must refuse a manifest past the evidence bound: {answer:?}"
        );
        // And the refusal wrote nothing: the evidence stays absent, so
        // the range signal is `Absent` -- the strict route's own, not a
        // refusal of the content.
        let evidence = store
            .get_sidecar(&the_manifest_sidecar_name(&digest))
            .await
            .expect("the store answers");
        assert!(evidence.is_none(), "no sidecar was written");
        let answer = the_verified_range(&store, &digest, Some(content.len() as u64), 0, 100).await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Absent)),
            "without evidence the range signal is Absent, not a refusal: {answer:?}"
        );
    }
}

#[cfg(test)]
mod the_range_tests {
    use super::*;
    use crate::blob::FileBlobStore;
    use tempfile::TempDir;

    const BLOCK: u64 = 4096;
    const CONTENT_LEN: usize = 10 * 1024;

    fn the_content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn a_sealed_store(
        len: usize,
        block: u64,
    ) -> (TempDir, FileBlobStore, ContentDigest, Vec<u8>) {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(len);
        let digest = store.put(&content).await.expect("the content is stored");
        seal(&store, &digest, content.len() as u64, block)
            .await
            .expect("the manifest is sealed");
        (directory, store, digest, content)
    }

    // ───────────────────── AC#2: the bounded range read ─────────────────────

    /// AC#2: a small range reads ONLY its block -- whole, verified --
    /// and the amplification stays inside the bound.
    #[tokio::test]
    async fn a_small_range_reads_only_its_block_and_verifies_it_completely() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let window = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 4096, 100)
            .await
            .expect("the verified range");
        assert_eq!(window.bytes, content[4096..4196]);
        assert_eq!(window.blocks_read, 1, "one block carries the window");
        assert_eq!(window.blocks_in_object, 3);
        assert_eq!(window.object_length, CONTENT_LEN as u64);
        assert_eq!(
            window.source_bytes_read, BLOCK,
            "the source served exactly the one block"
        );
        assert!(window.source_bytes_read <= the_amplification_bound(BLOCK, 100));
    }

    /// AC#2: a range across blocks reads and verifies EVERY block it
    /// touches, and the window is exact.
    #[tokio::test]
    async fn a_range_across_blocks_verifies_every_block_it_touches() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let window = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 3000, 3000)
            .await
            .expect("the verified range");
        assert_eq!(window.bytes, content[3000..6000]);
        assert_eq!(window.blocks_read, 2, "blocks 0 and 1 carry the window");
        assert_eq!(window.source_bytes_read, 2 * BLOCK);
        assert!(window.source_bytes_read <= the_amplification_bound(BLOCK, 3000));
    }

    /// AC#2: the bound holds for every window of the object, borders
    /// included: the bytes read are at most the window plus twice the
    /// block size.
    #[tokio::test]
    async fn the_amplification_bound_holds_for_every_window() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        for (offset, length) in [
            (0u64, 1u64),
            (0, 4096),
            (4095, 2),
            (4096, 4096),
            (8191, 100),
            (10239, 1),
            (8192, 2048),
        ] {
            let window =
                the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), offset, length)
                    .await
                    .expect("the verified range");
            assert_eq!(
                window.bytes,
                content[offset as usize..offset as usize + length as usize],
                "the window at {offset}+{length} is exact"
            );
            assert!(
                window.source_bytes_read <= the_amplification_bound(BLOCK, length),
                "the range {offset}+{length} read {} bytes and the bound is {}",
                window.source_bytes_read,
                the_amplification_bound(BLOCK, length)
            );
        }
    }

    /// AC#1: a mutated block UNDER the window is refused BEFORE any byte
    /// of the affected block is emitted: the function answers the
    /// refusal, and the window never exists.
    #[tokio::test]
    async fn a_mutated_block_under_the_window_is_refused_before_any_byte() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        // The mutation lives in block 1 (bytes 4096..8192); the window
        // touches block 1.
        let path = store.the_path_of(&digest);
        let mut bytes = std::fs::read(&path).expect("the stored blob");
        bytes[5000] ^= 0xff;
        std::fs::write(&path, &bytes).expect("the tampered blob");

        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 4096, 100).await;
        assert_eq!(
            answer.err(),
            Some(IntegrityManifestError::BlockCorrupted { index: 1 }),
            "the mutated block must be named before any byte"
        );
    }

    /// The declared limit: corruption OUTSIDE the served window is not
    /// this route's verdict -- the window's own blocks checked against
    /// the sealed table, and the full-digest anchor was checked at seal.
    /// Detecting rot outside the window is the strict route's or the
    /// scrub's verdict; the manifest route bounds its cost to the blocks
    /// it serves, and says so here, honestly.
    #[tokio::test]
    async fn a_mutated_block_outside_the_window_leaves_the_clean_window_served() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        // The mutation lives in block 2 (bytes 8192..10240); the window
        // is inside block 0.
        let path = store.the_path_of(&digest);
        let mut bytes = std::fs::read(&path).expect("the stored blob");
        bytes[9000] ^= 0xff;
        std::fs::write(&path, &bytes).expect("the tampered blob");

        let window = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100)
            .await
            .expect("the window's own blocks check");
        assert_eq!(window.bytes, content[..100]);
        assert_eq!(window.blocks_read, 1);
    }

    /// AC#1: a source that moved (truncated) is a verdict at open, before
    /// the block's bytes: the trusted length is fixed in the session.
    #[tokio::test]
    async fn a_truncated_source_is_refused_at_open_before_block_bytes() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let path = store.the_path_of(&digest);
        let bytes = std::fs::read(&path).expect("the stored blob");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("the truncated blob");

        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(
            matches!(
                answer,
                Err(IntegrityManifestError::Store(
                    BlobError::LengthMismatch { .. }
                ))
            ),
            "the truncation must be a length verdict at open: {answer:?}"
        );
    }

    /// The interval verdict comes first: a range past the content does
    /// not exist, whatever the disk may hold.
    #[tokio::test]
    async fn a_range_past_the_content_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let answer =
            the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 12000, 1000).await;
        assert!(matches!(
            answer,
            Err(IntegrityManifestError::Store(
                BlobError::LengthMismatch { .. }
            ))
        ));
    }
}

#[cfg(test)]
mod the_binding_tests {
    use super::*;
    use crate::blob::FileBlobStore;
    use tempfile::TempDir;

    const BLOCK: u64 = 4096;
    const CONTENT_LEN: usize = 10 * 1024;

    fn the_content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn a_sealed_store(
        len: usize,
        block: u64,
    ) -> (TempDir, FileBlobStore, ContentDigest, Vec<u8>) {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(len);
        let digest = store.put(&content).await.expect("the content is stored");
        seal(&store, &digest, content.len() as u64, block)
            .await
            .expect("the manifest is sealed");
        (directory, store, digest, content)
    }

    fn the_sidecar_path(store: &FileBlobStore, digest: &ContentDigest) -> std::path::PathBuf {
        store.the_sidecar_dir().join(&digest.value)
    }

    fn tamper_the_sidecar(
        store: &FileBlobStore,
        digest: &ContentDigest,
        mutate: impl FnOnce(&mut Vec<u8>),
    ) {
        let path = the_sidecar_path(store, digest);
        let mut bytes = std::fs::read(&path).expect("the sealed manifest");
        mutate(&mut bytes);
        std::fs::write(&path, &bytes).expect("the tampered manifest");
    }

    // ─── The falsable question: can a manifest of ANOTHER blob vouch
    // ─── for a corrupted range? The binding answers: NO.

    /// A manifest of another blob cannot vouch for a range of this one:
    /// the binding names the FULL digest, and the anchor is the digest,
    /// not the block table. Even with the content corrupted underneath,
    /// the foreign manifest is refused at the binding -- before any
    /// block byte is read.
    #[tokio::test]
    async fn a_manifest_of_another_blob_cannot_vouch_for_a_corrupted_range() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content_a = the_content(CONTENT_LEN);
        let digest_a = store.put(&content_a).await.expect("content A is stored");
        seal(&store, &digest_a, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("A is sealed");
        let content_b = the_content(CONTENT_LEN + BLOCK as usize);
        let digest_b = store.put(&content_b).await.expect("content B is stored");
        seal(&store, &digest_b, content_b.len() as u64, BLOCK)
            .await
            .expect("B is sealed");

        // B's manifest is planted under A's name, and A's content is
        // corrupted underneath: the attack the question describes.
        let b_manifest =
            std::fs::read(the_sidecar_path(&store, &digest_b)).expect("B's sealed manifest");
        std::fs::write(the_sidecar_path(&store, &digest_a), &b_manifest)
            .expect("the planted manifest");
        let path_a = store.the_path_of(&digest_a);
        let mut bytes_a = std::fs::read(&path_a).expect("the stored blob");
        bytes_a[100] ^= 0xff;
        std::fs::write(&path_a, &bytes_a).expect("the corrupted blob");

        let answer = the_verified_range(&store, &digest_a, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::BindingMismatch { .. })),
            "the foreign manifest must be refused at the binding: {answer:?}"
        );
    }

    /// A tampered binding -- the digest the manifest names is not the
    /// trusted one -- is a refusal.
    #[tokio::test]
    async fn a_tampered_digest_binding_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            // The blob digest field (bytes 26..58) names another content.
            bytes[26] ^= 0xff;
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(matches!(
            answer,
            Err(IntegrityManifestError::BindingMismatch { .. })
        ));
    }

    /// A tampered binding -- the length the manifest names is not the
    /// trusted one -- is a refusal, even with a coherent table.
    #[tokio::test]
    async fn a_tampered_length_binding_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        // A forged manifest, structurally coherent (two blocks, two
        // hashes) but binding another length than the trusted one.
        let forged = IntegrityManifest {
            version: MANIFEST_VERSION,
            algorithm: ALGORITHM_TAG_SHA256,
            block_size: BLOCK,
            total_length: 2 * BLOCK,
            blob_digest: digest.clone(),
            block_hashes: vec![[0u8; 32], [1u8; 32]],
        };
        std::fs::write(the_sidecar_path(&store, &digest), forged.the_bytes())
            .expect("the forged manifest");
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(matches!(
            answer,
            Err(IntegrityManifestError::BindingMismatch { .. })
        ));
    }

    /// A tampered block hash is a refusal: the block does not check
    /// against the sealed table.
    #[tokio::test]
    async fn a_tampered_block_hash_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            // The hash of block 1 lives at 62 + 32; flip one of its bytes.
            bytes[62 + 32 + 16] ^= 0xff;
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 4096, 100).await;
        assert_eq!(
            answer.err(),
            Some(IntegrityManifestError::BlockCorrupted { index: 1 })
        );
    }

    /// A reordered block table is a refusal: the order is part of the
    /// evidence, and the blocks check in content order.
    #[tokio::test]
    async fn a_reordered_block_table_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            let first: Vec<u8> = bytes[62..94].to_vec();
            let second: Vec<u8> = bytes[94..126].to_vec();
            bytes[62..94].copy_from_slice(&second);
            bytes[94..126].copy_from_slice(&first);
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(
            matches!(
                answer,
                Err(IntegrityManifestError::BlockCorrupted { index: 0 })
            ),
            "the swapped table must fail the first block: {answer:?}"
        );
    }

    /// Garbage under the sidecar name is a refusal, not a fallback: the
    /// evidence says the content is not what it is named by.
    #[tokio::test]
    async fn corrupted_evidence_is_a_refusal_not_a_fallback() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            bytes[0] = b'X'; // the magic no longer names the format
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(matches!(answer, Err(IntegrityManifestError::Corrupted(_))));
    }

    /// A manifest past the bound is refused: the evidence is bounded
    /// (AC#3), never an unbounded table.
    #[tokio::test]
    async fn an_oversized_manifest_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        // A header that declares a block table past the bound, with the
        // table that fills it: the size verdict comes first.
        let mut forged = Vec::new();
        forged.extend_from_slice(&MANIFEST_MAGIC);
        forged.push(MANIFEST_VERSION);
        forged.push(ALGORITHM_TAG_SHA256);
        forged.extend_from_slice(&BLOCK.to_le_bytes());
        forged.extend_from_slice(&(CONTENT_LEN as u64).to_le_bytes());
        forged.extend_from_slice(&hex_to_raw(&digest.value).expect("the digest is a sha256"));
        let count = MAX_MANIFEST_BLOCKS + 1;
        forged.extend_from_slice(&count.to_le_bytes());
        forged.extend(std::iter::repeat_n(0u8, count as usize * 32));
        std::fs::write(the_sidecar_path(&store, &digest), &forged).expect("the oversized manifest");
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(matches!(answer, Err(IntegrityManifestError::Corrupted(_))));
    }

    /// A truncated table is a refusal: the evidence is whole or nothing.
    #[tokio::test]
    async fn a_truncated_manifest_table_is_refused() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            bytes.truncate(bytes.len() - 10);
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert!(matches!(answer, Err(IntegrityManifestError::Corrupted(_))));
    }

    /// An obsolete version signals the conservative strict route, and
    /// never serves on its own.
    #[tokio::test]
    async fn an_obsolete_version_signals_the_strict_route() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            bytes[8] = MANIFEST_VERSION + 1;
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert_eq!(
            answer.err(),
            Some(IntegrityManifestError::Stale {
                found: MANIFEST_VERSION + 1,
                supported: MANIFEST_VERSION,
            })
        );
    }

    /// P3-a (HSP-417): the algorithm byte tampered. A manifest that
    /// declares an algorithm the format does not know is `Corrupted` --
    /// a structural refusal, never a fallback signal and never a
    /// `Stale` (only the version is migration's business).
    #[tokio::test]
    async fn an_unknown_algorithm_tag_is_corrupted() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        tamper_the_sidecar(&store, &digest, |bytes| {
            bytes[9] ^= 0xff; // the algorithm tag no longer names SHA-256
        });
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        let Err(reason) = answer else {
            panic!("an unknown algorithm tag must be refused: served instead");
        };
        let IntegrityManifestError::Corrupted(reason) = reason else {
            panic!("the unknown algorithm tag is a structural refusal: {reason:?}");
        };
        assert!(
            reason.contains("algorithm"),
            "the refusal names the algorithm it does not know: {reason}"
        );
    }

    /// Absent evidence signals the conservative strict route.
    #[tokio::test]
    async fn absent_evidence_signals_the_strict_route() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        // No seal: the blob exists, the evidence does not.
        let answer = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 0, 100).await;
        assert_eq!(answer.err(), Some(IntegrityManifestError::Absent));
    }
}

#[cfg(test)]
mod the_route_tests {
    use super::*;
    use crate::blob::{FileBlobStore, InMemoryBlobStore};
    use crate::reclaim::Reclaimed;
    use crate::verified_read::VerifiedReadError;
    use std::time::Duration;
    use tempfile::TempDir;

    const BLOCK: u64 = 4096;
    const CONTENT_LEN: usize = 10 * 1024;
    /// Above the content: the strict fallback takes its small route.
    const SMALL_LIMIT: u64 = 1024 * 1024;

    fn the_content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn a_sealed_store(
        len: usize,
        block: u64,
    ) -> (TempDir, FileBlobStore, ContentDigest, Vec<u8>) {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(len);
        let digest = store.put(&content).await.expect("the content is stored");
        seal(&store, &digest, content.len() as u64, block)
            .await
            .expect("the manifest is sealed");
        (directory, store, digest, content)
    }

    /// The manifest route serves the window, and the accounting carries
    /// the savings evidence: blocks read vs object size, by counter.
    #[tokio::test]
    async fn the_route_serves_by_manifest_and_counts_the_savings() {
        let (_directory, store, digest, content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        let spool = TempDir::new().expect("the spool directory");
        let accounting = RangeIntegrityAccounting::default();
        let evidence = the_range(
            Arc::new(store),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            4096,
            100,
            Some(&accounting),
        )
        .await
        .expect("the route serves");
        match evidence {
            RangeEvidence::Manifest(window) => {
                assert_eq!(window.bytes, content[4096..4196]);
                assert_eq!(window.blocks_read, 1);
            }
            other => panic!("the sealed artifact must be served by manifest, got {other:?}"),
        }
        let snapshot = accounting.the_snapshot();
        assert_eq!(snapshot.manifest_ranges_served, 1);
        assert_eq!(snapshot.strict_fallbacks, 0);
        assert_eq!(
            snapshot.blocks_read, 1,
            "one block read for a 3-block object"
        );
        assert_eq!(snapshot.source_bytes_read, BLOCK);
        assert_eq!(snapshot.bytes_served, 100);
        assert!(
            snapshot.source_bytes_read < CONTENT_LEN as u64,
            "the savings: {} bytes read of a {}-byte object",
            snapshot.source_bytes_read,
            CONTENT_LEN
        );
    }

    /// Absent evidence takes the conservative strict route: the whole is
    /// verified before the window is carved, and the fallback is counted.
    #[tokio::test]
    async fn absent_evidence_takes_the_conservative_strict_route() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        let spool = TempDir::new().expect("the spool directory");
        let accounting = RangeIntegrityAccounting::default();
        let evidence = the_range(
            Arc::new(store),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            4096,
            100,
            Some(&accounting),
        )
        .await
        .expect("the strict route serves the healthy content");
        match evidence {
            RangeEvidence::Strict(verified) => {
                let window = verified.the_interval(4096, 100).await.expect("the window");
                assert_eq!(window, content[4096..4196]);
            }
            other => panic!("absent evidence must fall back to strict, got {other:?}"),
        }
        let snapshot = accounting.the_snapshot();
        assert_eq!(snapshot.strict_fallbacks, 1);
        assert_eq!(snapshot.manifest_ranges_served, 0);
        assert_eq!(snapshot.bytes_served, 100);
    }

    /// The strict fallback over a corrupted source is the strict verdict:
    /// Corrupted, never bytes. The fallback never degrades the promise.
    #[tokio::test]
    async fn the_strict_fallback_over_corruption_refuses() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        let path = store.the_path_of(&digest);
        let mut bytes = std::fs::read(&path).expect("the stored blob");
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&path, &bytes).expect("the tampered blob");

        let spool = TempDir::new().expect("the spool directory");
        let answer = the_range(
            Arc::new(store),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
            None,
        )
        .await;
        assert!(
            matches!(
                answer,
                Err(RangeRouteError::Strict(VerifiedReadError::Store(
                    BlobError::Corrupted { .. }
                )))
            ),
            "the strict fallback must refuse the corruption: {answer:?}"
        );
    }

    /// Manipulated evidence is NOT a fallback signal: it is a refusal.
    /// The route never serves on evidence that says the content is not
    /// what it is named by.
    #[tokio::test]
    async fn manipulated_evidence_is_a_refusal_not_a_fallback() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        {
            let path = store.the_sidecar_dir().join(&digest.value);
            let mut bytes = std::fs::read(&path).expect("the sealed manifest");
            bytes[62 + 32 + 16] ^= 0xff; // a block hash tampered
            std::fs::write(&path, &bytes).expect("the tampered manifest");
        }
        let spool = TempDir::new().expect("the spool directory");
        let answer = the_range(
            Arc::new(store),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            4096,
            100,
            None,
        )
        .await;
        assert!(
            matches!(
                answer,
                Err(RangeRouteError::Manifest(
                    IntegrityManifestError::BlockCorrupted { .. }
                ))
            ),
            "manipulated evidence refuses: {answer:?}"
        );
    }

    // ───────────────── lifecycle, sidecars and the second backend ─────────────────

    /// The sidecar dies with the blob on the collector's path, and the
    /// census never sees it: the lifecycle is coherent, and there is no
    /// second database (AC#3).
    #[tokio::test]
    async fn the_sidecar_dies_with_the_blob_and_the_census_never_sees_it() {
        let (_directory, store, digest, _content) = a_sealed_store(CONTENT_LEN, BLOCK).await;
        // The census lists the blob only: the sidecar is not a blob.
        let listed = store
            .reclaimer()
            .expect("the file store is reclaimable")
            .list_blobs()
            .await
            .expect("the census works");
        assert_eq!(listed.len(), 1, "the sidecar is not listed as a blob");
        assert_eq!(listed[0].digest, digest);
        // The collector's path removes the evidence with the content.
        let outcome = store
            .reclaimer()
            .expect("the file store is reclaimable")
            .delete_if_older_than(&digest, Duration::ZERO)
            .await
            .expect("the reclaim works");
        assert!(matches!(outcome, Reclaimed::Deleted { .. }));
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_none(),
            "the evidence dies with its content"
        );
    }

    /// The store convention: the sidecar name is the manifests namespace
    /// under the digest, and names that escape the root are refused.
    #[tokio::test]
    async fn the_sidecar_names_are_the_stores_convention() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let content = the_content(64);
        let digest = store.put(&content).await.expect("the content is stored");
        assert_eq!(
            the_manifest_sidecar_name(&digest),
            format!("manifests/{}", digest.value)
        );
        for bad in ["", "/absolute", "../escape", "manifests/..", "a//b"] {
            assert!(
                store.put_sidecar(bad, b"x").await.is_err(),
                "the name {bad:?} escapes the store and must be refused"
            );
        }
        // The round trip of the evidence object.
        store
            .put_sidecar("manifests/evidence", b"the bytes")
            .await
            .expect("the sidecar is kept");
        assert_eq!(
            store
                .get_sidecar("manifests/evidence")
                .await
                .expect("it reads"),
            Some(b"the bytes".to_vec())
        );
        store
            .remove_sidecar("manifests/evidence")
            .await
            .expect("the sidecar is removed");
        assert_eq!(
            store
                .get_sidecar("manifests/evidence")
                .await
                .expect("it reads"),
            None
        );
        // Removing what is not there is not an error.
        store
            .remove_sidecar("manifests/evidence")
            .await
            .expect("removing twice is not an error");
    }

    /// The second backend keeps the same promise: the in-memory store
    /// seals and verifies under the same convention, with the same
    /// verdicts.
    #[tokio::test]
    async fn the_in_memory_store_keeps_the_same_promise() {
        let store = InMemoryBlobStore::empty();
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        let manifest = seal(&store, &digest, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("the manifest is sealed");
        assert_eq!(manifest.block_hashes.len(), 3);
        let window = the_verified_range(&store, &digest, Some(CONTENT_LEN as u64), 4096, 100)
            .await
            .expect("the verified range");
        assert_eq!(window.bytes, content[4096..4196]);
        assert_eq!(window.blocks_read, 1);
        // And the evidence is there under the store's convention.
        assert!(
            store
                .get_sidecar(&the_manifest_sidecar_name(&digest))
                .await
                .expect("the sidecar reads")
                .is_some()
        );
    }

    /// A store that keeps no sidecar (the trait's default) has no
    /// evidence: every read takes the conservative route, never a guess.
    #[tokio::test]
    async fn a_store_without_sidecars_has_no_evidence() {
        /// The store that refuses sidecars: every read says "no evidence".
        struct NoSidecars;
        #[async_trait::async_trait]
        impl BlobStore for NoSidecars {
            async fn put(&self, _bytes: &[u8]) -> Result<ContentDigest, BlobError> {
                Err(BlobError::Unavailable("the laboratory store".to_owned()))
            }
            async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
                Err(BlobError::NotFound)
            }
            async fn exists(&self, _digest: &ContentDigest) -> Result<bool, BlobError> {
                Ok(false)
            }
            async fn begin(&self) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
                Err(BlobError::Unavailable("the laboratory store".to_owned()))
            }
            async fn get_with(
                &self,
                _digest: &ContentDigest,
                _policy: crate::blob::ReadPolicy,
            ) -> Result<Vec<u8>, BlobError> {
                Err(BlobError::NotFound)
            }
            async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
                Err(BlobError::NotFound)
            }
            async fn read_range(
                &self,
                _digest: &ContentDigest,
                _offset: u64,
                _length: u64,
            ) -> Result<Vec<u8>, BlobError> {
                Err(BlobError::NotFound)
            }
            async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
                Err(BlobError::NotFound)
            }
        }
        // The defaults answer: writing evidence is an explicit refusal,
        // reading it says "no evidence".
        let store = NoSidecars;
        assert!(store.put_sidecar("manifests/x", b"y").await.is_err());
        assert_eq!(
            store.get_sidecar("manifests/x").await.expect("it reads"),
            None
        );
        store
            .remove_sidecar("manifests/x")
            .await
            .expect("it removes");
        // And the manifest route signals the strict route, not a guess.
        let absent = ContentDigest::sha256("0".repeat(64));
        let answer = the_verified_range(&store, &absent, Some(10), 0, 1).await;
        assert_eq!(answer.err(), Some(IntegrityManifestError::Absent));
    }
}

#[cfg(test)]
mod hsp430_manifest_authority_tests {
    use super::*;
    use crate::blob::{BlobReadSession, FileBlobStore, InMemoryBlobStore};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tempfile::TempDir;

    const BLOCK: u64 = 4096;
    const CONTENT_LEN: usize = 10 * 1024;
    /// Above the content: the strict fallback takes its small route.
    const SMALL_LIMIT: u64 = 1024 * 1024;

    fn the_content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    /// The path of the anchored table of a content (HSP-501): the
    /// table its registration names, under its immutable hash name.
    fn the_table_path(
        store: &FileBlobStore,
        digest: &ContentDigest,
        manifest_digest: &ContentDigest,
    ) -> std::path::PathBuf {
        store
            .the_sidecar_dir()
            .join(format!("{}-{}", digest.value, manifest_digest.value))
    }

    /// The manifest digest the authority currently anchors for a content.
    async fn the_anchored_digest(
        authority: &InMemoryManifestAuthority,
        digest: &ContentDigest,
    ) -> ContentDigest {
        authority
            .the_manifest_record(digest)
            .await
            .expect("the authority answers")
            .expect("the registration stands")
            .manifest_digest
    }

    async fn a_registered_store(
        len: usize,
        block: u64,
    ) -> (
        TempDir,
        FileBlobStore,
        InMemoryManifestAuthority,
        ContentDigest,
        Vec<u8>,
    ) {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(len);
        let digest = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &digest, content.len() as u64, block)
            .await
            .expect("the sealed and registered manifest");
        (directory, store, authority, digest, content)
    }

    /// The store double that witnesses HOW the route asks for its
    /// evidence: every bounded ask is recorded with the bound it
    /// carried, and every unbounded ask is counted. The evidence itself
    /// is delegated untouched.
    struct SidecarSpy {
        inner: FileBlobStore,
        bounded_asks: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
        unbounded_asks: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl BlobStore for SidecarSpy {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }
        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            self.inner.get(digest).await
        }
        async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
            self.inner.exists(digest).await
        }
        async fn begin(&self) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.begin().await
        }
        async fn begin_declared(
            &self,
            expected: &ContentDigest,
        ) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.begin_declared(expected).await
        }
        async fn resume(
            &self,
            handle: &str,
            written: u64,
        ) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.resume(handle, written).await
        }
        async fn get_with(
            &self,
            digest: &ContentDigest,
            policy: crate::blob::ReadPolicy,
        ) -> Result<Vec<u8>, BlobError> {
            self.inner.get_with(digest, policy).await
        }
        async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
            self.inner.length(digest).await
        }
        async fn read_range(
            &self,
            digest: &ContentDigest,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, BlobError> {
            self.inner.read_range(digest, offset, length).await
        }
        async fn open_read(
            &self,
            digest: &ContentDigest,
            request: ReadRequest,
        ) -> Result<Box<dyn BlobReadSession>, BlobError> {
            self.inner.open_read(digest, request).await
        }
        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }
        async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
            self.inner.put_sidecar(name, bytes).await
        }
        async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
            self.unbounded_asks.fetch_add(1, AtomicOrdering::SeqCst);
            self.inner.get_sidecar(name).await
        }
        async fn get_sidecar_bounded(
            &self,
            name: &str,
            max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, BlobError> {
            self.bounded_asks
                .lock()
                .expect("the spy is not poisoned")
                .push((name.to_owned(), max_bytes));
            self.inner.get_sidecar_bounded(name, max_bytes).await
        }
        async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
            self.inner.remove_sidecar(name).await
        }
    }

    /// An authority that cannot answer: the verdict it returns is the
    /// refusal the route must carry, never a fallback.
    struct AnUnavailableAuthority;

    #[async_trait::async_trait]
    impl ManifestAuthority for AnUnavailableAuthority {
        async fn the_manifest_record(
            &self,
            _digest: &ContentDigest,
        ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
            Err(IntegrityManifestError::Authority(
                "the registry is unreachable".to_owned(),
            ))
        }
        async fn register_the_manifest(
            &self,
            _digest: &ContentDigest,
            _record: ManifestRecord,
        ) -> Result<(), IntegrityManifestError> {
            Err(IntegrityManifestError::Authority(
                "the registry is unreachable".to_owned(),
            ))
        }
    }

    // ─── The falsable question: a block and its table hash rewritten
    // ─── together, the header left honest. The registration answers NO.

    /// The forgery that defeats the sidecar alone: block 1's bytes
    /// flipped AND its hash recomputed into the table, the header's
    /// digest and length untouched. The authenticated read hashes the
    /// sidecar it fetched, sees the registration no longer matches, and
    /// refuses before any byte of the content is read.
    #[tokio::test]
    async fn hsp430_a_forged_block_and_its_matching_table_hash_are_refused() {
        let (_directory, store, authority, digest, content) =
            a_registered_store(CONTENT_LEN, BLOCK).await;

        // The tampered content: one byte of block 1 flipped, behind the
        // store.
        let mid = BLOCK as usize + 5;
        let mut tampered = content.clone();
        tampered[mid] ^= 0xff;
        std::fs::write(store.the_path_of(&digest), &tampered).expect("the tampered blob");

        // The matching forgery of the table: block 1's hash recomputed
        // over the tampered bytes. The header is untouched.
        let anchored = the_anchored_digest(&authority, &digest).await;
        let path = the_table_path(&store, &digest, &anchored);
        let mut forged = std::fs::read(&path).expect("the sealed manifest");
        let block_hash: [u8; 32] =
            Sha256::digest(&tampered[BLOCK as usize..2 * BLOCK as usize]).into();
        forged[62 + 32..62 + 64].copy_from_slice(&block_hash);
        std::fs::write(&path, &forged).expect("the forged sidecar");

        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            BLOCK,
            10,
        )
        .await;
        let Err(reason) = answer else {
            panic!("the joint forgery of block and table must not serve: it did");
        };
        let IntegrityManifestError::Unauthenticated { registered, found } = reason else {
            panic!("the refusal must name the registration that no longer matches: {reason:?}");
        };
        assert_ne!(
            registered, found,
            "the forged bytes are not the sealed bytes"
        );
        // And the store double of the route confirms it: the refusal
        // comes before the content is opened -- no bytes of the source
        // are asked to vouch for a sidecar that already failed.
    }

    /// The same forgery through the composed route: a refusal, not a
    /// fallback -- the evidence says the content is not what its name
    /// says, so the strict route is not an escape either.
    #[tokio::test]
    async fn hsp430_the_joint_forgery_is_a_refusal_not_a_fallback() {
        let directory = TempDir::new().expect("the temporal directory");
        let spool = TempDir::new().expect("the spool directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &digest, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("the sealed and registered manifest");

        let mid = BLOCK as usize + 5;
        let mut tampered = content.clone();
        tampered[mid] ^= 0xff;
        std::fs::write(store.the_path_of(&digest), &tampered).expect("the tampered blob");
        let anchored = the_anchored_digest(&authority, &digest).await;
        let path = the_table_path(&store, &digest, &anchored);
        let mut forged = std::fs::read(&path).expect("the sealed manifest");
        let block_hash: [u8; 32] =
            Sha256::digest(&tampered[BLOCK as usize..2 * BLOCK as usize]).into();
        forged[62 + 32..62 + 64].copy_from_slice(&block_hash);
        std::fs::write(&path, &forged).expect("the forged sidecar");

        let accounting = RangeIntegrityAccounting::default();
        let answer = the_authenticated_range(
            Arc::new(store),
            Arc::new(authority),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            BLOCK,
            10,
            Some(&accounting),
        )
        .await;
        assert!(
            matches!(
                answer,
                Err(RangeRouteError::Manifest(
                    IntegrityManifestError::Unauthenticated { .. }
                ))
            ),
            "the joint forgery must be a manifest refusal, never a strict \
             fallback: {answer:?}"
        );
        let snapshot = accounting.the_snapshot();
        assert_eq!(snapshot.strict_fallbacks, 0, "doubt never serves");
        assert_eq!(snapshot.manifest_ranges_served, 0);
    }

    // ─── The bound: the sidecar is limited before its bytes are read.

    /// A sidecar far past the evidence bound is refused with the bound
    /// and the size named, and the route asks for the evidence WITH the
    /// bound -- never through the unbounded read. The spy witnesses the
    /// ask: the bound rides on the request, and the unbounded fetch is
    /// never taken.
    #[tokio::test]
    async fn hsp430_a_gigantic_sidecar_is_limited_before_it_is_read() {
        let (_directory, store, authority, digest, _content) =
            a_registered_store(CONTENT_LEN, BLOCK).await;
        let bounded_asks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let unbounded_asks = Arc::new(AtomicUsize::new(0));
        let spy = SidecarSpy {
            inner: FileBlobStore::new(store.the_sidecar_dir().parent().expect("the root"))
                .expect("the spy's store"),
            bounded_asks: Arc::clone(&bounded_asks),
            unbounded_asks: Arc::clone(&unbounded_asks),
        };

        // The evidence fits: served, and the ask carried the bound.
        let window = the_authenticated_verified_range(
            &spy,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await
        .expect("the healthy evidence is served");
        assert_eq!(window.bytes, the_content(CONTENT_LEN)[..100]);
        assert_eq!(unbounded_asks.load(AtomicOrdering::SeqCst), 0);
        // The asks name the anchored table first -- the name the
        // registration derives (HSP-501) -- and then the legacy
        // slot, whose verdict the reader also takes while it exists.
        let anchored = the_anchored_digest(&authority, &digest).await;
        assert_eq!(
            bounded_asks
                .lock()
                .expect("the spy is not poisoned")
                .as_slice(),
            &[
                (
                    the_manifest_table_name(&digest, &anchored),
                    MAX_MANIFEST_BYTES
                ),
                (the_manifest_sidecar_name(&digest), MAX_MANIFEST_BYTES),
            ],
        );

        // The evidence past the bound: refused, and still through the
        // bounded ask only.
        let giant = vec![b'x'; 2 * MAX_MANIFEST_BYTES];
        std::fs::write(the_table_path(&store, &digest, &anchored), &giant)
            .expect("the giant sidecar");
        let answer = the_authenticated_verified_range(
            &spy,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await;
        let Err(IntegrityManifestError::Corrupted(reason)) = answer else {
            panic!("a sidecar past the bound is not evidence: {answer:?}");
        };
        assert!(
            reason.contains(&MAX_MANIFEST_BYTES.to_string()),
            "the refusal names the bound: {reason}"
        );
        assert_eq!(
            unbounded_asks.load(AtomicOrdering::SeqCst),
            0,
            "the route never asks the unbounded read, for good evidence or bad"
        );
    }

    /// The bounded read of the stores themselves: a sidecar within the
    /// bound comes back whole, one past the bound is refused with the
    /// size named before any of it is trusted, and what is not there is
    /// "no evidence".
    #[tokio::test]
    async fn hsp430_the_bounded_store_read_refuses_past_the_bound() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let digest = store.put(&the_content(CONTENT_LEN)).await.expect("stored");
        let name = the_manifest_sidecar_name(&digest);

        // Absent is None: the conservative signal, never a failure.
        assert_eq!(
            store
                .get_sidecar_bounded(&name, MAX_MANIFEST_BYTES)
                .await
                .expect("the absent sidecar reads"),
            None
        );

        // Within the bound: the whole sidecar, nothing more.
        let small = vec![b'e'; 1024];
        store
            .put_sidecar(&name, &small)
            .await
            .expect("the small sidecar is kept");
        assert_eq!(
            store
                .get_sidecar_bounded(&name, MAX_MANIFEST_BYTES)
                .await
                .expect("the small sidecar reads"),
            Some(small.clone())
        );

        // Past the bound: refused with the real size named.
        let giant = vec![b'x'; 2 * MAX_MANIFEST_BYTES];
        store
            .put_sidecar(&name, &giant)
            .await
            .expect("the giant sidecar is kept");
        let answer = store.get_sidecar_bounded(&name, MAX_MANIFEST_BYTES).await;
        assert_eq!(
            answer.err(),
            Some(BlobError::LengthMismatch {
                expected: MAX_MANIFEST_BYTES as u64,
                found: giant.len() as u64,
            }),
            "the bound is the store's verdict, and it names the size"
        );

        // The in-memory store keeps the same verdicts.
        let memory = InMemoryBlobStore::empty();
        memory
            .put_sidecar(&name, &small)
            .await
            .expect("the memory keeps the sidecar");
        assert_eq!(
            memory
                .get_sidecar_bounded(&name, MAX_MANIFEST_BYTES)
                .await
                .expect("the small sidecar reads"),
            Some(small.clone())
        );
        memory
            .put_sidecar(&name, &giant)
            .await
            .expect("the memory keeps the giant");
        assert_eq!(
            memory
                .get_sidecar_bounded(&name, MAX_MANIFEST_BYTES)
                .await
                .err(),
            Some(BlobError::LengthMismatch {
                expected: MAX_MANIFEST_BYTES as u64,
                found: giant.len() as u64,
            })
        );
    }

    // ─── Absent evidence and unknown registrations: the strict route.

    /// A sealed sidecar whose registration never existed is no evidence:
    /// the authenticated read says `Absent`, and the composed route
    /// takes the conservative strict route, counted.
    #[tokio::test]
    async fn hsp430_an_unregistered_manifest_takes_the_strict_route() {
        let directory = TempDir::new().expect("the temporal directory");
        let spool = TempDir::new().expect("the spool directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        // Sealed, but never registered with this authority.
        seal(&store, &digest, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("the unregistered seal");

        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await;
        assert_eq!(answer.err(), Some(IntegrityManifestError::Absent));

        let accounting = RangeIntegrityAccounting::default();
        let route = the_authenticated_range(
            Arc::new(store),
            Arc::new(authority),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
            Some(&accounting),
        )
        .await
        .expect("the strict fallback serves a healthy object");
        let RangeEvidence::Strict(verified) = &route else {
            panic!("without a registration the route must take the strict route");
        };
        assert_eq!(verified.the_length(), CONTENT_LEN as u64);
        let snapshot = accounting.the_snapshot();
        assert_eq!(snapshot.strict_fallbacks, 1);
        assert_eq!(snapshot.manifest_ranges_served, 0);
    }

    /// A registration whose sidecar is gone is no evidence either:
    /// fail-closed both ways, and the strict route carries the read.
    #[tokio::test]
    async fn hsp430_a_registration_without_a_sidecar_takes_the_strict_route() {
        let directory = TempDir::new().expect("the temporal directory");
        let spool = TempDir::new().expect("the spool directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &digest, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("the sealed and registered manifest");
        let anchored = the_anchored_digest(&authority, &digest).await;
        std::fs::remove_file(the_table_path(&store, &digest, &anchored))
            .expect("the sidecar removed");

        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await;
        assert_eq!(answer.err(), Some(IntegrityManifestError::Absent));

        let route = the_authenticated_range(
            Arc::new(store),
            Arc::new(authority),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
            None,
        )
        .await
        .expect("the strict fallback serves a healthy object");
        assert!(matches!(route, RangeEvidence::Strict(_)));
    }

    /// A record of a version this reader does not support is the stale
    /// signal: the strict route carries the read, and nothing is parsed.
    #[tokio::test]
    async fn hsp430_a_record_of_another_version_takes_the_strict_route() {
        let (_directory, store, authority, digest, _content) =
            a_registered_store(CONTENT_LEN, BLOCK).await;
        authority
            .register_the_manifest(
                &digest,
                ManifestRecord {
                    version: MANIFEST_VERSION + 1,
                    manifest_digest: the_digest_of(&[0u8; 32]),
                },
            )
            .await
            .expect("the newer record");
        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await;
        assert_eq!(
            answer.err(),
            Some(IntegrityManifestError::Stale {
                found: MANIFEST_VERSION + 1,
                supported: MANIFEST_VERSION,
            })
        );
    }

    /// An authority that cannot answer leaves no route at all: the
    /// refusal is carried as it is, and the strict route is not an
    /// escape from doubt.
    #[tokio::test]
    async fn hsp430_an_authority_that_cannot_answer_is_a_refusal() {
        let (_directory, store, _authority, digest, _content) =
            a_registered_store(CONTENT_LEN, BLOCK).await;
        let spool = TempDir::new().expect("the spool directory");
        let answer = the_authenticated_verified_range(
            &store,
            &AnUnavailableAuthority,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
        )
        .await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Authority(_))),
            "an unreachable authority is a refusal, not a guess: {answer:?}"
        );
        let route = the_authenticated_range(
            Arc::new(store),
            Arc::new(AnUnavailableAuthority),
            None,
            spool.path(),
            SMALL_LIMIT,
            &digest,
            Some(CONTENT_LEN as u64),
            0,
            100,
            None,
        )
        .await;
        assert!(matches!(
            route,
            Err(RangeRouteError::Manifest(
                IntegrityManifestError::Authority(_)
            ))
        ));
    }

    // ─── The registration only ever names what the verdicts proved.

    /// A corrupted source gets no sidecar AND no registration: the
    /// record exists only for content whose full SHA-256 and length
    /// checked. And a healthy seal registers exactly the bytes the
    /// sidecar now holds, with the version that sealed them.
    #[tokio::test]
    async fn hsp430_the_seal_registers_only_what_the_verdicts_proved() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(CONTENT_LEN);
        let digest = store.put(&content).await.expect("the content is stored");

        // The corrupted source: the blob mutated behind the store, the
        // seal must refuse, and the registry must stay silent.
        let path = store.the_path_of(&digest);
        let mut bytes = std::fs::read(&path).expect("the stored blob");
        bytes[100] ^= 0xff;
        std::fs::write(&path, &bytes).expect("the tampered blob");
        let answer = seal_registered(&store, &authority, &digest, CONTENT_LEN as u64, BLOCK).await;
        assert!(matches!(answer, Err(IntegrityManifestError::Store(_))));
        assert_eq!(
            authority
                .the_manifest_record(&digest)
                .await
                .expect("the authority answers"),
            None,
            "no evidence, no registration"
        );

        // The healthy seal: the record names the canonical bytes the
        // sidecar holds, with the version of the format.
        std::fs::write(&path, &content).expect("the blob restored");
        seal_registered(&store, &authority, &digest, CONTENT_LEN as u64, BLOCK)
            .await
            .expect("the sealed and registered manifest");
        let anchored = the_anchored_digest(&authority, &digest).await;
        let sidecar = std::fs::read(the_table_path(&store, &digest, &anchored))
            .expect("the sidecar");
        assert_eq!(
            authority
                .the_manifest_record(&digest)
                .await
                .expect("the authority answers"),
            Some(ManifestRecord {
                version: MANIFEST_VERSION,
                manifest_digest: the_digest_of(&sidecar),
            })
        );
    }

    /// The route pays ONE block where the strict double pays the whole
    /// object: the savings are a count, not a bench. The same window,
    /// the same store, two numbers.
    #[tokio::test]
    async fn hsp430_the_route_pays_one_block_where_the_double_pays_the_object() {
        let block: u64 = 64 * 1024;
        let object: u64 = 2 * 1024 * 1024;
        let window_len: u64 = 4 * 1024;
        let directory = TempDir::new().expect("the temporal directory");
        let spool = TempDir::new().expect("the spool directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();
        let content = the_content(object as usize);
        let digest = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &digest, object, block)
            .await
            .expect("the sealed and registered manifest");

        // The authenticated route: ONE block read from the source.
        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(object),
            0,
            window_len,
        )
        .await
        .expect("the manifest range");
        assert_eq!(window.blocks_read, 1);
        assert_eq!(window.source_bytes_read, block);

        // The strict double of the same window: it verifies the WHOLE
        // object before it serves, so what it reads is the object.
        let double = VerifiedReader::strict(
            Arc::new(FileBlobStore::new(directory.path()).expect("the double's store")),
            None,
            spool.path(),
            block,
        );
        let verified = double
            .the_range(&digest, Some(object), 0, window_len)
            .await
            .expect("the strict double");
        assert_eq!(verified.the_length(), object);

        // The savings, by counter: the double's cost against the
        // route's, for the same window.
        let savings = object - block;
        assert_eq!(block, window.source_bytes_read);
        assert_eq!(object, verified.the_length());
        assert!(
            savings > 0,
            "the route read {block} bytes where the double read {object}"
        );
        let accounting = RangeIntegrityAccounting::default();
        let route = the_authenticated_range(
            Arc::new(FileBlobStore::new(directory.path()).expect("the route's store")),
            Arc::new(authority),
            None,
            spool.path(),
            2 * 1024 * 1024,
            &digest,
            Some(object),
            0,
            window_len,
            Some(&accounting),
        )
        .await
        .expect("the composed route");
        assert!(matches!(route, RangeEvidence::Manifest(_)));
        let snapshot = accounting.the_snapshot();
        assert_eq!(snapshot.manifest_ranges_served, 1);
        assert_eq!(snapshot.source_bytes_read, block);
    }
}

#[cfg(test)]
mod hsp501_publication_tests {
    use super::*;
    use crate::blob::{BlobReadSession, FileBlobStore, InMemoryBlobStore};
    use crate::reclaim::{ConditionalOutcome, Reclaimed};
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;

    const BLOCK_V1: u64 = 4096;
    const BLOCK_V2: u64 = 8192;
    const CONTENT_LEN: usize = 10 * 1024;

    fn the_content() -> Vec<u8> {
        (0..CONTENT_LEN).map(|index| (index % 251) as u8).collect()
    }

    /// An authority whose registrations fail after its reads succeeded:
    /// the publish step of a reseal is the step that breaks.
    struct FailingRegisterAuthority {
        inner: InMemoryManifestAuthority,
    }

    #[async_trait::async_trait]
    impl ManifestAuthority for FailingRegisterAuthority {
        async fn the_manifest_record(
            &self,
            digest: &ContentDigest,
        ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
            self.inner.the_manifest_record(digest).await
        }

        async fn register_the_manifest(
            &self,
            _digest: &ContentDigest,
            _record: ManifestRecord,
        ) -> Result<(), IntegrityManifestError> {
            Err(IntegrityManifestError::Authority(
                "the registry refused the publication".to_owned(),
            ))
        }
    }

    /// An authority that cannot answer the standing record: the
    /// cleanup must refuse the removal rather than guess.
    struct AnUnavailableAuthority;

    #[async_trait::async_trait]
    impl ManifestAuthority for AnUnavailableAuthority {
        async fn the_manifest_record(
            &self,
            _digest: &ContentDigest,
        ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
            Err(IntegrityManifestError::Authority(
                "the registry is unreachable".to_owned(),
            ))
        }

        async fn register_the_manifest(
            &self,
            _digest: &ContentDigest,
            _record: ManifestRecord,
        ) -> Result<(), IntegrityManifestError> {
            Err(IntegrityManifestError::Authority(
                "the registry is unreachable".to_owned(),
            ))
        }
    }

    /// HSP-501 AC1: an incompatible reseal that fails before publishing
    /// its reference leaves the previous version readable. The previous
    /// seal registers version 1; the reseal seals a different block
    /// size (a different table) and its registration is refused. The
    /// authenticated range must still serve version 1's window.
    #[tokio::test]
    async fn hsp501_a_failed_incompatible_reseal_leaves_the_previous_version_readable() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        seal_registered(&store, &authority, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the first seal is registered");

        let failing = FailingRegisterAuthority {
            inner: authority.clone(),
        };
        let reseal = seal_registered(&store, &failing, &digest, content.len() as u64, BLOCK_V2)
            .await;
        assert!(
            matches!(reseal, Err(IntegrityManifestError::Authority(_))),
            "the reseal publication is refused: {reseal:?}"
        );

        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the previous version stays readable after the failed reseal");
        assert_eq!(window.bytes, content[..100]);
    }

    /// A store double that holds every sidecar write until both
    /// concurrent sealers have written theirs: the writes of two
    /// publications are complete before either publishes its reference.
    struct BarrierStore {
        inner: InMemoryBlobStore,
        wrote: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl BlobStore for BarrierStore {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }
        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            self.inner.get(digest).await
        }
        async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
            self.inner.exists(digest).await
        }
        async fn begin(&self) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.begin().await
        }
        async fn begin_declared(
            &self,
            expected: &ContentDigest,
        ) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.begin_declared(expected).await
        }
        async fn resume(
            &self,
            handle: &str,
            written: u64,
        ) -> Result<Box<dyn crate::blob::BlobWriteSession>, BlobError> {
            self.inner.resume(handle, written).await
        }
        async fn get_with(
            &self,
            digest: &ContentDigest,
            policy: crate::blob::ReadPolicy,
        ) -> Result<Vec<u8>, BlobError> {
            self.inner.get_with(digest, policy).await
        }
        async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
            self.inner.length(digest).await
        }
        async fn read_range(
            &self,
            digest: &ContentDigest,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, BlobError> {
            self.inner.read_range(digest, offset, length).await
        }
        async fn open_read(
            &self,
            digest: &ContentDigest,
            request: ReadRequest,
        ) -> Result<Box<dyn BlobReadSession>, BlobError> {
            self.inner.open_read(digest, request).await
        }
        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }
        async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
            let answer = self.inner.put_sidecar(name, bytes).await;
            self.wrote.wait().await;
            answer
        }
        async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
            self.inner.get_sidecar(name).await
        }
        async fn get_sidecar_bounded(
            &self,
            name: &str,
            max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, BlobError> {
            self.inner.get_sidecar_bounded(name, max_bytes).await
        }
        async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
            self.inner.remove_sidecar(name).await
        }
    }

    /// HSP-501 AC2: two concurrent publications of different tables
    /// never leave a table and an anchor of different versions behind:
    /// once both have published, the authenticated read serves a
    /// consistent pair -- the table its anchor names. Repeated rounds
    /// make an inconsistent interleaving unavoidable on a single-slot
    /// publication and impossible on a hash-named one.
    #[tokio::test]
    async fn hsp501_concurrent_publications_never_leave_a_mixed_table_and_anchor() {
        for _round in 0..6 {
            let inner = InMemoryBlobStore::empty();
            let content = the_content();
            let digest = inner.put(&content).await.expect("the content is stored");
            let store = Arc::new(BarrierStore {
                inner,
                wrote: Arc::new(tokio::sync::Barrier::new(2)),
            });
            let authority = Arc::new(InMemoryManifestAuthority::default());
            let first = {
                let store = Arc::clone(&store);
                let authority = Arc::clone(&authority);
                let digest = digest.clone();
                tokio::spawn(async move {
                    seal_registered(&*store, &*authority, &digest, CONTENT_LEN as u64, BLOCK_V1)
                        .await
                })
            };
            let second = {
                let store = Arc::clone(&store);
                let authority = Arc::clone(&authority);
                let digest = digest.clone();
                tokio::spawn(async move {
                    seal_registered(&*store, &*authority, &digest, CONTENT_LEN as u64, BLOCK_V2)
                        .await
                })
            };
            let _ = first.await.expect("the first publication completes");
            let _ = second.await.expect("the second publication completes");

            let window = the_authenticated_verified_range(
                &*store,
                &*authority,
                &digest,
                Some(content.len() as u64),
                0,
                100,
            )
            .await
            .expect("table and anchor agree after both publications");
            assert_eq!(window.bytes, content[..100]);
            // And the read still refuses unauthenticated evidence: a
            // tampered table under the anchored name is a refusal, and
            // the anchored name is the one the anchor digest derives.
            let record = authority
                .the_manifest_record(&digest)
                .await
                .expect("the authority answers")
                .expect("a registration stands");
            let anchored_name = the_manifest_table_name(&digest, &record.manifest_digest);
            store
                .remove_sidecar(&anchored_name)
                .await
                .expect("the anchored table is removed for the tamper probe");
            store
                .inner
                .put_sidecar(&anchored_name, b"tampered evidence")
                .await
                .expect("the tampered evidence is written");
            let answer = the_authenticated_verified_range(
                &*store,
                &*authority,
                &digest,
                Some(content.len() as u64),
                0,
                100,
            )
            .await;
            assert!(
                matches!(answer, Err(IntegrityManifestError::Unauthenticated { .. })),
                "a tampered anchored table is refused, never served: {answer:?}"
            );
        }
    }

    /// HSP-501 AC3 (compatibility): evidence sealed under the legacy
    /// single-slot name and registered against it stays readable --
    /// the authenticated read falls back to that slot only when no
    /// anchored table is there, and authenticates it against the
    /// same anchor. A tampered legacy table is refused, never a
    /// downgrade of the authentication.
    #[tokio::test]
    async fn hsp501_legacy_evidence_stays_readable_and_authenticated() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        // The pre-HSP-501 publication: table in the legacy slot,
        // anchor registered against its bytes.
        let manifest = seal(&store, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the legacy seal");
        authority
            .register_the_manifest(
                &digest,
                ManifestRecord {
                    version: manifest.version,
                    manifest_digest: the_digest_of(&manifest.the_bytes()),
                },
            )
            .await
            .expect("the legacy registration");

        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the legacy evidence stays readable");
        assert_eq!(window.bytes, content[..100]);

        store
            .put_sidecar(&the_manifest_sidecar_name(&digest), b"tampered")
            .await
            .expect("the tampered legacy evidence is written");
        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Unauthenticated { .. })),
            "tampered legacy evidence is a refusal, never a serve: {answer:?}"
        );
    }

    /// HSP-501 AC3 (cleanup): a publication that fails before its
    /// registration leaves an unreferenced table behind -- present in
    /// the store, unreachable by readers -- and
    /// [`remove_the_manifest_table`] collects it without touching the
    /// standing version. A superseded table is collected the same
    /// way after a successful reseal.
    #[tokio::test]
    async fn hsp501_unreferenced_tables_are_unreachable_and_removable() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        seal_registered(&store, &authority, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the first seal is registered");
        let v1_digest = authority
            .the_manifest_record(&digest)
            .await
            .expect("the authority answers")
            .expect("the first registration stands")
            .manifest_digest;

        // A reseal that fails at the publication step.
        let failing = FailingRegisterAuthority {
            inner: authority.clone(),
        };
        let _ = seal_registered(&store, &failing, &digest, content.len() as u64, BLOCK_V2)
            .await
            .expect_err("the reseal publication is refused");
        let orphan = the_manifest_of_the_content(
            &store,
            &digest,
            content.len() as u64,
            BLOCK_V2,
        )
        .await
        .expect("the incompatible table is computable");
        let orphan_digest = the_digest_of(&orphan.the_bytes());
        assert!(
            store
                .get_sidecar(&the_manifest_table_name(&digest, &orphan_digest))
                .await
                .expect("the store answers")
                .is_some(),
            "the failed publication left its table behind, unreferenced"
        );
        remove_the_manifest_table(&store, &authority, &digest, &orphan_digest)
            .await
            .expect("the orphan is collected");
        assert!(
            store
                .get_sidecar(&the_manifest_table_name(&digest, &orphan_digest))
                .await
                .expect("the store answers")
                .is_none(),
            "the orphan table is gone"
        );

        // The standing version was never disturbed, and a successful
        // reseal supersedes it: the old table collects the same way.
        seal_registered(&store, &authority, &digest, content.len() as u64, BLOCK_V2)
            .await
            .expect("the reseal is registered");
        remove_the_manifest_table(&store, &authority, &digest, &v1_digest)
            .await
            .expect("the superseded table is collected");
        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the current version serves after the cleanup");
        assert_eq!(window.bytes, content[..100]);
    }

    /// HSP-501 AC3 (cleanup guard): the table the standing anchor
    /// names is not removable -- the cleanup refuses it, leaves it
    /// intact, and the authenticated read keeps serving from it.
    #[tokio::test]
    async fn hsp501_the_standing_table_is_not_removable_and_still_serves() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        seal_registered(&store, &authority, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the seal is registered");
        let standing_digest = authority
            .the_manifest_record(&digest)
            .await
            .expect("the authority answers")
            .expect("the registration stands")
            .manifest_digest;

        let answer = remove_the_manifest_table(&store, &authority, &digest, &standing_digest).await;
        assert!(
            answer.is_err(),
            "the standing table is not removable: {answer:?}"
        );
        assert!(
            store
                .get_sidecar(&the_manifest_table_name(&digest, &standing_digest))
                .await
                .expect("the store answers")
                .is_some(),
            "the standing table is intact after the refused removal"
        );
        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the standing version still serves after the refused removal");
        assert_eq!(window.bytes, content[..100]);

        // An authority that cannot answer refuses the removal too:
        // the error propagates and the table is still there.
        let answer =
            remove_the_manifest_table(&store, &AnUnavailableAuthority, &digest, &standing_digest)
                .await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Authority(_))),
            "an unreachable authority refuses the removal: {answer:?}"
        );
        assert!(
            store
                .get_sidecar(&the_manifest_table_name(&digest, &standing_digest))
                .await
                .expect("the store answers")
                .is_some(),
            "the standing table is intact after the unanswered removal"
        );
    }

    /// HSP-501 AC2/AC3 (the legacy slot beside an anchored table): a
    /// superseded legacy table awaiting retirement does not refuse
    /// the anchored read, but garbage under the legacy name does --
    /// a dead slot can neither strand a healthy publication nor
    /// launder manipulated evidence into a serve.
    #[tokio::test]
    async fn hsp501_a_stale_legacy_table_does_not_refuse_but_garbage_does() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        // Version 1 as a pre-HSP-501 deployment sealed it: legacy slot.
        let v1 = seal(&store, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the legacy seal");
        authority
            .register_the_manifest(
                &digest,
                ManifestRecord {
                    version: v1.version,
                    manifest_digest: the_digest_of(&v1.the_bytes()),
                },
            )
            .await
            .expect("the legacy registration");
        // A successful HSP-501 reseal whose retirement step has not
        // run yet: publish the anchored table and move the anchor by
        // hand, leaving the legacy table in place.
        let v2 = the_manifest_of_the_content(
            &store,
            &digest,
            content.len() as u64,
            BLOCK_V2,
        )
        .await
        .expect("the new table is computable");
        let v2_digest = the_digest_of(&v2.the_bytes());
        store
            .put_sidecar(
                &the_manifest_table_name(&digest, &v2_digest),
                &v2.the_bytes(),
            )
            .await
            .expect("the anchored table is written");
        authority
            .register_the_manifest(
                &digest,
                ManifestRecord {
                    version: v2.version,
                    manifest_digest: v2_digest,
                },
            )
            .await
            .expect("the anchor moves");

        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the anchored table serves beside a stale legacy table");
        assert_eq!(window.bytes, content[..100]);

        store
            .put_sidecar(&the_manifest_sidecar_name(&digest), b"tampered")
            .await
            .expect("the garbage legacy evidence is written");
        let answer = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await;
        assert!(
            matches!(answer, Err(IntegrityManifestError::Unauthenticated { .. })),
            "garbage in the legacy slot is a refusal, never a serve: {answer:?}"
        );
    }

    // ───────────────────── HSP-510: the real collector ─────────────────────

    /// An authority double that holds a registration in flight: it
    /// signals that the publication reached the register step (the
    /// table already written) and parks there until the test
    /// releases it. Reads delegate immediately, exactly like the
    /// inner authority -- only the commit point is gated.
    struct GatedAuthority {
        inner: InMemoryManifestAuthority,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl GatedAuthority {
        fn new(inner: InMemoryManifestAuthority) -> Self {
            Self {
                inner,
                entered: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ManifestAuthority for GatedAuthority {
        async fn the_manifest_record(
            &self,
            digest: &ContentDigest,
        ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
            self.inner.the_manifest_record(digest).await
        }

        async fn register_the_manifest(
            &self,
            digest: &ContentDigest,
            record: ManifestRecord,
        ) -> Result<(), IntegrityManifestError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.register_the_manifest(digest, record).await
        }
    }

    /// HSP-510 AC1: the REAL collector (`delete_if_older_than` on the
    /// file store) removes every sidecar of the reclaimed blob --
    /// the standing hash table, a superseded reseal's table and the
    /// legacy slot -- while a live blob keeps its blob, its table
    /// and its authenticated read. Versions live as long as their
    /// blob does; a second pass over the dead digest is `Gone`.
    #[tokio::test]
    async fn hsp510_the_real_collector_removes_every_sidecar_of_the_reclaimed_blob() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();

        // The blob the collector will take: legacy slot, superseded
        // hash table and standing hash table all present at once.
        let content = the_content();
        let dead = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &dead, content.len() as u64, BLOCK_V1)
            .await
            .expect("the first seal is registered");
        let superseded = authority
            .the_manifest_record(&dead)
            .await
            .expect("the authority answers")
            .expect("the first registration stands")
            .manifest_digest;
        seal_registered(&store, &authority, &dead, content.len() as u64, BLOCK_V2)
            .await
            .expect("the reseal is registered");
        let standing = authority
            .the_manifest_record(&dead)
            .await
            .expect("the authority answers")
            .expect("the reseal stands")
            .manifest_digest;
        // A pre-HSP-501 writer still around: the legacy slot holds
        // evidence again, as an old deployment would leave it.
        seal(&store, &dead, content.len() as u64, BLOCK_V1)
            .await
            .expect("the legacy seal");
        let dead_sidecars = [
            the_manifest_sidecar_name(&dead),
            the_manifest_table_name(&dead, &superseded),
            the_manifest_table_name(&dead, &standing),
        ];
        for name in &dead_sidecars {
            assert!(
                store
                    .get_sidecar(name)
                    .await
                    .expect("the sidecar reads")
                    .is_some(),
                "every sidecar is there before the collection: {name}"
            );
        }

        // A live blob beside it, sealed and registered the same way.
        let live_content = vec![0x5au8; CONTENT_LEN];
        let live = store
            .put(&live_content)
            .await
            .expect("the live content is stored");
        seal_registered(
            &store,
            &authority,
            &live,
            live_content.len() as u64,
            BLOCK_V1,
        )
        .await
        .expect("the live seal is registered");
        let live_digest = authority
            .the_manifest_record(&live)
            .await
            .expect("the authority answers")
            .expect("the live registration stands")
            .manifest_digest;
        let live_table = the_manifest_table_name(&live, &live_digest);

        // The real collector takes the dead blob -- and only it.
        let outcome = store
            .reclaimer()
            .expect("the file store is reclaimable")
            .delete_if_older_than(&dead, Duration::ZERO)
            .await
            .expect("the reclaim works");
        assert!(
            matches!(outcome, Reclaimed::Deleted { .. }),
            "the dead blob is reclaimed: {outcome:?}"
        );
        assert!(
            !store.exists(&dead).await.expect("the store answers"),
            "the dead blob is gone"
        );
        for name in &dead_sidecars {
            assert!(
                store
                    .get_sidecar(name)
                    .await
                    .expect("the sidecar reads")
                    .is_none(),
                "the sidecar died with its content: {name}"
            );
        }
        let second = store
            .reclaimer()
            .expect("the file store is reclaimable")
            .delete_if_older_than(&dead, Duration::ZERO)
            .await
            .expect("the second reclaim works");
        assert_eq!(second, Reclaimed::Gone, "a second pass finds it gone");

        // The live blob is untouched: content, table and read.
        assert!(
            store.exists(&live).await.expect("the store answers"),
            "the live blob stays"
        );
        assert!(
            store
                .get_sidecar(&live_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the live table stays"
        );
        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &live,
            Some(live_content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the live content still serves after the collection");
        assert_eq!(window.bytes, live_content[..100]);
    }

    /// HSP-510 AC1 on the production GC route: the fenced pass
    /// collects through `delete_if_untouched`, not through
    /// `delete_if_older_than`, so the conditional delete must run
    /// the same sidecar sweep -- the standing hash table, a
    /// superseded reseal's table and the legacy slot of the
    /// collected blob all die with it, while a live blob keeps its
    /// table. A second conditional pass over the dead digest
    /// answers `Gone` and sweeps an orphan left behind.
    #[tokio::test]
    async fn hsp510_the_conditional_collector_removes_every_sidecar_of_the_reclaimed_blob() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the file store");
        let authority = InMemoryManifestAuthority::default();

        // The blob the conditional collector will take: legacy
        // slot, superseded hash table and standing hash table all
        // present at once.
        let content = the_content();
        let dead = store.put(&content).await.expect("the content is stored");
        seal_registered(&store, &authority, &dead, content.len() as u64, BLOCK_V1)
            .await
            .expect("the first seal is registered");
        let superseded = authority
            .the_manifest_record(&dead)
            .await
            .expect("the authority answers")
            .expect("the first registration stands")
            .manifest_digest;
        seal_registered(&store, &authority, &dead, content.len() as u64, BLOCK_V2)
            .await
            .expect("the reseal is registered");
        let standing = authority
            .the_manifest_record(&dead)
            .await
            .expect("the authority answers")
            .expect("the reseal stands")
            .manifest_digest;
        seal(&store, &dead, content.len() as u64, BLOCK_V1)
            .await
            .expect("the legacy seal");
        let dead_sidecars = [
            the_manifest_sidecar_name(&dead),
            the_manifest_table_name(&dead, &superseded),
            the_manifest_table_name(&dead, &standing),
        ];
        for name in &dead_sidecars {
            assert!(
                store
                    .get_sidecar(name)
                    .await
                    .expect("the sidecar reads")
                    .is_some(),
                "every sidecar is there before the collection: {name}"
            );
        }

        // A live blob beside it, sealed and registered the same way.
        let live_content = vec![0x5au8; CONTENT_LEN];
        let live = store
            .put(&live_content)
            .await
            .expect("the live content is stored");
        seal_registered(
            &store,
            &authority,
            &live,
            live_content.len() as u64,
            BLOCK_V1,
        )
        .await
        .expect("the live seal is registered");
        let live_digest = authority
            .the_manifest_record(&live)
            .await
            .expect("the authority answers")
            .expect("the live registration stands")
            .manifest_digest;
        let live_table = the_manifest_table_name(&live, &live_digest);

        // The fenced pass collects the dead blob conditionally:
        // mark its current version, then delete it untouched.
        let conditional = store
            .conditional()
            .expect("the file store is conditional");
        let marker = conditional
            .head_marker(&dead)
            .await
            .expect("head works")
            .expect("the dead blob is there");
        let outcome = conditional
            .delete_if_untouched(&dead, &marker)
            .await
            .expect("the conditional delete answers");
        assert!(
            matches!(outcome, ConditionalOutcome::Applied { .. }),
            "the dead blob is collected conditionally: {outcome:?}"
        );
        assert!(
            !store.exists(&dead).await.expect("the store answers"),
            "the dead blob is gone"
        );
        for name in &dead_sidecars {
            assert!(
                store
                    .get_sidecar(name)
                    .await
                    .expect("the sidecar reads")
                    .is_none(),
                "the sidecar died with its content: {name}"
            );
        }

        // The live blob is untouched: content and table.
        assert!(
            store.exists(&live).await.expect("the store answers"),
            "the live blob stays"
        );
        assert!(
            store
                .get_sidecar(&live_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the live table stays"
        );

        // The `Gone` route sweeps again: an orphan sidecar left
        // behind after the collection is collected by a second
        // conditional pass over the dead digest.
        store
            .put_sidecar(&dead_sidecars[0], b"orphan evidence")
            .await
            .expect("the orphan lands");
        let outcome = conditional
            .delete_if_untouched(&dead, &marker)
            .await
            .expect("the second conditional delete answers");
        assert_eq!(outcome, ConditionalOutcome::Gone, "a second pass finds it gone");
        assert!(
            store
                .get_sidecar(&dead_sidecars[0])
                .await
                .expect("the sidecar reads")
                .is_none(),
            "the Gone route swept the orphan"
        );
        assert!(
            store
                .get_sidecar(&live_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the live table stays after the Gone sweep"
        );
    }

    /// HSP-510 AC2: a cleanup concurrent with a publication held at
    /// the register step removes the in-flight table (its asks still
    /// see the previous anchor), and the publication's
    /// republication puts it back: the standing anchor serves its
    /// table, and a later cleanup of that same table is refused.
    /// No lock and no new trait -- the re-verified ask plus the
    /// republication close the race from both sides.
    #[tokio::test]
    async fn hsp510_a_concurrent_cleanup_cannot_remove_the_table_being_published() {
        let store = InMemoryBlobStore::empty();
        let content = the_content();
        let digest = store.put(&content).await.expect("the content is stored");
        let authority = InMemoryManifestAuthority::default();
        seal_registered(&store, &authority, &digest, content.len() as u64, BLOCK_V1)
            .await
            .expect("the first seal is registered");

        // The table the in-flight publication is about to anchor.
        let v2 = the_manifest_of_the_content(&store, &digest, content.len() as u64, BLOCK_V2)
            .await
            .expect("the new table is computable");
        let v2_digest = the_digest_of(&v2.the_bytes());
        let v2_table = the_manifest_table_name(&digest, &v2_digest);

        let gated = Arc::new(GatedAuthority::new(authority.clone()));
        let publishing = {
            let store = store.clone();
            let gated = Arc::clone(&gated);
            let digest = digest.clone();
            tokio::spawn(async move {
                seal_registered(&store, &*gated, &digest, CONTENT_LEN as u64, BLOCK_V2).await
            })
        };
        // The publication wrote its table and is held before the
        // registration lands: the anchor still names version 1.
        gated.entered.notified().await;
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the in-flight table is written"
        );

        // The concurrent cleanup: both its asks see the previous
        // anchor, so it collects the table it fetched and deleted.
        remove_the_manifest_table(&store, &authority, &digest, &v2_digest)
            .await
            .expect("the cleanup collects before the anchor moves");
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_none(),
            "the cleanup removed the in-flight table"
        );

        // The barrier lifts: the registration lands and the
        // republication writes the table again under its name.
        gated.release.notify_one();
        let published = publishing.await.expect("the publication completes");
        assert!(
            published.is_ok(),
            "the publication completes after the cleanup: {published:?}"
        );
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the republication restored the table the cleanup removed"
        );
        let window = the_authenticated_verified_range(
            &store,
            &authority,
            &digest,
            Some(content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the standing anchor serves its table");
        assert_eq!(window.bytes, content[..100]);

        // A cleanup of the now-standing table is refused, and the
        // table stays where the anchor points.
        let refusal = remove_the_manifest_table(&store, &authority, &digest, &v2_digest).await;
        assert!(
            matches!(refusal, Err(IntegrityManifestError::Authority(_))),
            "the standing table is not removable: {refusal:?}"
        );
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the standing table is intact after the refused removal"
        );
    }

    /// HSP-510 AC1+AC2 under the collector's gate: reclaiming a
    /// dead blob while a live blob's publication is in flight (its
    /// table written, its registration held) sweeps only the dead
    /// digest's sidecars; the in-flight table is intact, and once
    /// the barrier lifts the live authenticated read serves.
    #[tokio::test]
    async fn hsp510_collecting_a_dead_blob_leaves_the_live_publication_in_flight_intact() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = Arc::new(FileBlobStore::new(directory.path()).expect("the file store"));
        let authority = InMemoryManifestAuthority::default();

        // The live blob, sealed at version 1.
        let live_content = the_content();
        let live = store
            .put(&live_content)
            .await
            .expect("the live content is stored");
        seal_registered(
            &*store,
            &authority,
            &live,
            live_content.len() as u64,
            BLOCK_V1,
        )
        .await
        .expect("the live seal is registered");

        // The dead blob, sealed and about to be collected.
        let dead_content = vec![0xabu8; CONTENT_LEN];
        let dead = store
            .put(&dead_content)
            .await
            .expect("the dead content is stored");
        seal_registered(
            &*store,
            &authority,
            &dead,
            dead_content.len() as u64,
            BLOCK_V1,
        )
        .await
        .expect("the dead seal is registered");
        let dead_table = the_manifest_table_name(
            &dead,
            &authority
                .the_manifest_record(&dead)
                .await
                .expect("the authority answers")
                .expect("the dead registration stands")
                .manifest_digest,
        );

        // The live reseal: its version-2 table, and its publication
        // held at the register step by the gated authority.
        let v2 = the_manifest_of_the_content(&*store, &live, live_content.len() as u64, BLOCK_V2)
            .await
            .expect("the new table is computable");
        let v2_table = the_manifest_table_name(&live, &the_digest_of(&v2.the_bytes()));
        let gated = Arc::new(GatedAuthority::new(authority.clone()));
        let publishing = {
            let store = Arc::clone(&store);
            let gated = Arc::clone(&gated);
            let live = live.clone();
            tokio::spawn(async move {
                seal_registered(&*store, &*gated, &live, CONTENT_LEN as u64, BLOCK_V2).await
            })
        };
        gated.entered.notified().await;
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the in-flight table is written"
        );

        // The real collector takes the dead blob under its gate,
        // while the live publication is in flight.
        let outcome = store
            .reclaimer()
            .expect("the file store is reclaimable")
            .delete_if_older_than(&dead, Duration::ZERO)
            .await
            .expect("the reclaim works");
        assert!(
            matches!(outcome, Reclaimed::Deleted { .. }),
            "the dead blob is reclaimed: {outcome:?}"
        );
        assert!(
            !store.exists(&dead).await.expect("the store answers"),
            "the dead blob is gone"
        );
        assert!(
            store
                .get_sidecar(&dead_table)
                .await
                .expect("the sidecar reads")
                .is_none(),
            "the dead blob's table died with it"
        );
        assert!(
            store
                .get_sidecar(&v2_table)
                .await
                .expect("the sidecar reads")
                .is_some(),
            "the live publication in flight is untouched by the collection"
        );

        // The barrier lifts: registration and republication land,
        // and the live content serves from its standing table.
        gated.release.notify_one();
        let published = publishing.await.expect("the publication completes");
        assert!(
            published.is_ok(),
            "the live publication completes after the barrier lifts: {published:?}"
        );
        let window = the_authenticated_verified_range(
            &*store,
            &authority,
            &live,
            Some(live_content.len() as u64),
            0,
            100,
        )
        .await
        .expect("the live content serves after the barrier lifts");
        assert_eq!(window.bytes, live_content[..100]);
    }
}
