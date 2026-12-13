//! The authenticated per-fragment route, served block by block.
//!
//! The strict reader verifies the WHOLE content before it serves a byte
//! of it, and it pays for that with a private spool whose size is the
//! size of the content: an artifact of two gigabytes needs two gigabytes
//! of temporary disk, or an explicit refusal. The manifest route pays
//! with the blocks it touches instead: the evidence is a small table of
//! block hashes, anchored to the FULL SHA-256 digest of the content by a
//! registration in an authority that is NOT the byte store, and every
//! block is verified WHOLE before a byte of it is served.
//!
//! This module is the serving half of that route:
//!
//! - [`VerifiedManifestSource`] opens the evidence of a content: the
//!   sidecar's bytes are hashed and compared with the authority's
//!   registration BEFORE the evidence is parsed, and the parsed evidence
//!   is bound to the trusted digest and length before a byte of the
//!   content is read.
//! - [`VerifiedBlockStream`] serves the WHOLE content block by block
//!   through ONE native read session: the memory it holds is one block,
//!   and the disk it uses is none.
//! - [`VerifiedWindowStream`] serves a WINDOW block by block: a
//!   manifest-aware decorator pins ONE range covering the touched blocks,
//!   without a whole-object proof. Plain stores retain one native range
//!   per block. The verification buffer holds one block plus the bounded
//!   native transport chunk; no whole-object buffer or spool is used.
//!
//! What it refuses to do:
//!
//! - It does not serve a block that does not check: the block is
//!   verified WHOLE against the sealed table before any of its bytes are
//!   handed out, and a block that does not check is a refusal.
//! - It does not serve on doubtful evidence: an absent or obsolete
//!   registration is the conservative strict route's signal, and
//!   anything else -- manipulated evidence, a foreign binding, a
//!   corrupt block -- is a refusal, never a fallback.
//! - It does not change the identity of the content: the digest the
//!   client sees is the digest the evidence is anchored to, and the
//!   manifest adds no bytes to the content and removes none.

use std::sync::Arc;

use hodei_evidence::ContentDigest;
use sha2::{Digest, Sha256};

use crate::blob::{
    BlobError, BlobReadSession, BlobStore, READ_CHUNK_CEILING_BYTES, ReadRange, ReadRequest,
};
use crate::integrity_manifest::{
    IntegrityManifest, IntegrityManifestError, ManifestAuthority, the_authenticated_evidence,
};

/// The authenticated evidence of one content, ready to serve.
///
/// The evidence was fetched under the bound, hashed and compared with
/// the authority's registration, parsed, and bound to the trusted digest
/// and length. What is left is the table of block hashes under that
/// anchor: the per-fragment evidence a serving reads.
pub struct VerifiedManifestSource {
    /// The store the content comes from: ONE store, ONE digest, for the
    /// whole life of the source.
    store: Arc<dyn BlobStore>,
    /// The digest of the content, as the trusted metadata declares it.
    digest: ContentDigest,
    /// The length of the content, as the trusted metadata declares it.
    trusted_length: u64,
    /// The evidence: the table of block hashes under the anchor.
    evidence: IntegrityManifest,
}

impl VerifiedManifestSource {
    /// Opens the source of a content.
    ///
    /// The order is the promise's: the registration comes first (without
    /// it there is no evidence), the evidence is fetched under the bound
    /// and authenticated against the registration BEFORE it is parsed,
    /// and the binding against the trusted digest and length is checked
    /// before a byte of the content is read. An absent or obsolete
    /// registration is [`IntegrityManifestError::Absent`] /
    /// [`IntegrityManifestError::Stale`] -- the conservative strict
    /// route's signal. Everything else is a refusal.
    pub async fn open(
        store: Arc<dyn BlobStore>,
        authority: &dyn ManifestAuthority,
        digest: &ContentDigest,
        trusted_length: u64,
    ) -> Result<Self, IntegrityManifestError> {
        let evidence =
            the_authenticated_evidence(&*store, authority, digest, trusted_length).await?;
        Ok(Self {
            store,
            digest: digest.clone(),
            trusted_length,
            evidence,
        })
    }

    /// The size of one block of the evidence, in bytes.
    pub fn the_block_size(&self) -> u64 {
        self.evidence.block_size
    }

    /// The length of the content the evidence binds.
    pub fn the_length(&self) -> u64 {
        self.trusted_length
    }

    /// How many blocks the content holds.
    pub fn the_blocks(&self) -> u32 {
        self.evidence.block_hashes.len() as u32
    }

    /// The whole content, block by block.
    ///
    /// ONE native read session over the whole content, with the trusted
    /// length fixed at open: the blocks arrive in order, each one is
    /// verified WHOLE against the sealed table before it is handed out,
    /// and the memory the stream holds is one block. No spool, no disk,
    /// and the content's digest is the one the evidence is anchored to.
    pub async fn the_whole(&self) -> Result<VerifiedBlockStream, IntegrityManifestError> {
        let session = self
            .store
            .open_read(
                &self.digest,
                ReadRequest {
                    range: None,
                    expected_length: Some(self.trusted_length),
                },
            )
            .await?;
        Ok(VerifiedBlockStream::new(
            session,
            self.evidence.clone(),
            self.trusted_length,
        ))
    }

    /// A window of the content, block by block.
    ///
    /// Only the blocks the window touches are read, through a pinned
    /// manifest-aware range when available, otherwise one range per block.
    /// The trusted length is fixed at open and every block is verified WHOLE
    /// before any of its bytes are handed out. No spool is created; one block
    /// plus a bounded transport chunk is held and source bytes are bounded
    /// by the window plus twice the block size. A pinned source is never
    /// replaced after open: corruption or transport failure is explicit.
    pub async fn the_window(
        &self,
        offset: u64,
        length: u64,
    ) -> Result<VerifiedWindowStream, IntegrityManifestError> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.trusted_length)
        {
            return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                expected: length,
                found: self.trusted_length.saturating_sub(offset),
            }));
        }
        let mut window = VerifiedWindowStream::new(
            self.store.clone(),
            self.digest.clone(),
            self.trusted_length,
            self.evidence.clone(),
            offset,
            length,
        );
        if length > 0 {
            let start = u64::from(window.next) * self.evidence.block_size;
            let end = (u64::from(window.last) + 1)
                .saturating_mul(self.evidence.block_size)
                .min(self.trusted_length);
            if let Some(session) = self
                .store
                .open_manifest_read(
                    &self.digest,
                    ReadRequest {
                        range: Some(ReadRange {
                            offset: start,
                            length: end - start,
                        }),
                        expected_length: Some(self.trusted_length),
                    },
                )
                .await?
            {
                window.origin.observe(session.read_origin());
                let mut blocks =
                    VerifiedBlockStream::new(session, self.evidence.clone(), self.trusted_length);
                blocks.index = window.next;
                blocks.read = start;
                window.pinned = Some(blocks);
            }
        }
        Ok(window)
    }
}

impl std::fmt::Debug for VerifiedManifestSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedManifestSource")
            .field("length", &self.trusted_length)
            .field("block_size", &self.evidence.block_size)
            .finish_non_exhaustive()
    }
}

/// The whole content, verified block by block.
///
/// The stream reads the content ONCE, through ONE native session, and
/// hands out one verified block at a time. A block is complete before
/// it is compared with the sealed table, so a block that does not check
/// is a refusal and not one byte of it is ever handed out.
pub struct VerifiedBlockStream {
    origin: crate::blob::ReadOriginTracker,
    /// The session the content comes from; taken when the stream ends.
    session: Option<Box<dyn BlobReadSession>>,
    /// The evidence: the table of block hashes under the anchor.
    evidence: IntegrityManifest,
    /// The length the content is trusted to have.
    trusted_length: u64,
    /// The bytes of the block being filled.
    block: Vec<u8>,
    /// The hasher of the block being filled.
    hasher: Sha256,
    /// The index of the block being filled.
    index: u32,
    /// How many bytes of the content have been read.
    read: u64,
    /// The bytes of the chunk that did not fit the block being filled.
    pending: bytes::Bytes,
    /// Whether the content is exhausted.
    exhausted: bool,
    /// Whether the stream failed: a failed stream never hands out bytes
    /// again.
    failed: bool,
}

impl VerifiedBlockStream {
    /// A shared view of the origin observed by this stream.
    pub fn origin_tracker(&self) -> crate::blob::ReadOriginTracker {
        self.origin.clone()
    }

    fn new(
        session: Box<dyn BlobReadSession>,
        evidence: IntegrityManifest,
        trusted_length: u64,
    ) -> Self {
        let origin = crate::blob::ReadOriginTracker::default();
        origin.observe(session.read_origin());
        Self {
            origin,
            session: Some(session),
            block: Vec::with_capacity(evidence.block_size as usize),
            hasher: Sha256::new(),
            index: 0,
            read: 0,
            pending: bytes::Bytes::new(),
            exhausted: false,
            failed: false,
            evidence,
            trusted_length,
        }
    }

    /// The next block of the content, verified, or `None` when the
    /// content is over.
    ///
    /// The block is complete before it is compared with the sealed
    /// table: a block that does not check is
    /// [`IntegrityManifestError::BlockCorrupted`] and NOT ONE byte of
    /// it is handed out.
    pub async fn the_next_block(&mut self) -> Result<Option<Vec<u8>>, IntegrityManifestError> {
        if self.failed {
            return Ok(None);
        }
        loop {
            if self.block.len() as u64 == self.evidence.block_size {
                return self.the_verified_block().await.map(Some);
            }
            if self.pending.is_empty() && !self.exhausted {
                let chunk = {
                    let session = self.session.as_mut().ok_or_else(|| {
                        IntegrityManifestError::Corrupted("the stream lost its session".to_owned())
                    })?;
                    match session.next_chunk().await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => {
                            self.exhausted = true;
                            continue;
                        }
                        Err(error) => {
                            self.failed = true;
                            let _ = session.close().await;
                            return Err(error.into());
                        }
                    }
                };
                if chunk.len() > READ_CHUNK_CEILING_BYTES {
                    // The source broke the transport's contract: the
                    // chunk is refused before it is held.
                    self.failed = true;
                    if let Some(session) = self.session.as_mut() {
                        let _ = session.close().await;
                    }
                    return Err(IntegrityManifestError::Store(BlobError::Unavailable(
                        format!(
                            "the source handed a chunk of {} bytes, above the bound of {}",
                            chunk.len(),
                            READ_CHUNK_CEILING_BYTES
                        ),
                    )));
                }
                self.pending = chunk;
            }
            if self.pending.is_empty() {
                // The content is exhausted: the last block may be
                // partial, and it is verified like any other.
                if self.block.is_empty() {
                    self.the_length_verdict()?;
                    return Ok(None);
                }
                return self.the_verified_block().await.map(Some);
            }
            let room = (self.evidence.block_size - self.block.len() as u64) as usize;
            let take = room.min(self.pending.len());
            if self.block.capacity() == 0 {
                // Reserve on first use, without geometric growth past a
                // non-power-of-two block's payload capacity budget.
                self.block.reserve_exact(self.evidence.block_size as usize);
            }
            self.hasher.update(&self.pending[..take]);
            self.block.extend_from_slice(&self.pending[..take]);
            self.read += take as u64;
            self.pending = self.pending.slice(take..);
        }
    }

    /// How many bytes of the content the stream has read so far.
    pub fn the_bytes_read(&self) -> u64 {
        self.read
    }

    /// The length verdict at the end of the content: the stream owes
    /// what the trusted metadata declares.
    fn the_length_verdict(&self) -> Result<(), IntegrityManifestError> {
        if self.read != self.trusted_length {
            return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                expected: self.trusted_length,
                found: self.read,
            }));
        }
        if self.index as usize != self.evidence.block_hashes.len() {
            return Err(IntegrityManifestError::Corrupted(format!(
                "the content served {} blocks and the manifest names {}",
                self.index,
                self.evidence.block_hashes.len()
            )));
        }
        Ok(())
    }

    /// The block that is filled: it is compared with the sealed table
    /// WHOLE, and only then handed out.
    async fn the_verified_block(&mut self) -> Result<Vec<u8>, IntegrityManifestError> {
        let sealed: [u8; 32] = std::mem::replace(&mut self.hasher, Sha256::new())
            .finalize()
            .into();
        let index = self.index;
        let expected = self
            .evidence
            .block_hashes
            .get(index as usize)
            .copied()
            .ok_or_else(|| {
                IntegrityManifestError::Corrupted(format!(
                    "the content served more blocks than the manifest names ({index})"
                ))
            })?;
        if sealed != expected {
            // The block does not check: the stream fails and NOT ONE
            // byte of it is ever handed out.
            self.failed = true;
            if let Some(session) = self.session.as_mut() {
                let _ = session.close().await;
            }
            return Err(IntegrityManifestError::BlockCorrupted { index });
        }
        // The returned block owns its allocation. Allocate the next buffer
        // only on demand, never while this completed block is being served.
        let bytes = std::mem::take(&mut self.block);
        self.index += 1;
        Ok(bytes)
    }
}

impl std::fmt::Debug for VerifiedBlockStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedBlockStream")
            .field("length", &self.trusted_length)
            .field("block_size", &self.evidence.block_size)
            .field("blocks_read", &self.index)
            .finish_non_exhaustive()
    }
}

/// A window of the content, verified block by block.
///
/// The window is served from the blocks it touches, through a pinned
/// manifest-aware range or one native range per block. Every block is
/// verified WHOLE against the sealed table before its window bytes go out.
/// The next block is allocated only on demand: a completed block never
/// coexists with a preallocated successor. The payload budget bounds Vec
/// capacity, not allocator bookkeeping or physical allocation granularity.
/// Native transport chunks and the authenticated evidence table have their
/// separate bounds; transport is capped by [`READ_CHUNK_CEILING_BYTES`].
pub struct VerifiedWindowStream {
    origin: crate::blob::ReadOriginTracker,
    /// A manifest-aware decorator pins one range session for the window.
    pinned: Option<VerifiedBlockStream>,
    /// The store the content comes from.
    store: Arc<dyn BlobStore>,
    /// The digest the content is named by.
    digest: ContentDigest,
    /// The length the content is trusted to have.
    trusted_length: u64,
    /// The evidence: the table of block hashes under the anchor.
    evidence: IntegrityManifest,
    /// The last block the window touches.
    last: u32,
    /// The next block to read.
    next: u32,
    /// Where the window starts, in bytes from the origin of the content.
    offset: u64,
    /// How many bytes the window holds.
    length: u64,
    /// How many bytes of the window have been served.
    served: u64,
    /// Whether the stream failed: a failed stream never hands out bytes
    /// again.
    failed: bool,
}

impl VerifiedWindowStream {
    /// A shared view of the origins observed by this window's sessions.
    pub fn origin_tracker(&self) -> crate::blob::ReadOriginTracker {
        self.origin.clone()
    }

    fn new(
        store: Arc<dyn BlobStore>,
        digest: ContentDigest,
        trusted_length: u64,
        evidence: IntegrityManifest,
        offset: u64,
        length: u64,
    ) -> Self {
        let block_size = evidence.block_size;
        let first = if length == 0 {
            0u32
        } else {
            u32::try_from(offset / block_size).unwrap_or(u32::MAX)
        };
        let last = if length == 0 {
            0u32
        } else {
            u32::try_from((offset + length - 1) / block_size).unwrap_or(u32::MAX)
        };
        Self {
            origin: crate::blob::ReadOriginTracker::default(),
            pinned: None,
            store,
            digest,
            trusted_length,
            evidence,
            last,
            next: first,
            offset,
            length,
            served: 0,
            failed: false,
        }
    }

    /// The next chunk of the window, verified, or `None` when the window
    /// is over.
    pub async fn the_next_chunk(&mut self) -> Result<Option<Vec<u8>>, IntegrityManifestError> {
        let result = self.the_read_chunk().await;
        if result.is_err() {
            self.failed = true;
            if let Some(mut blocks) = self.pinned.take()
                && let Some(session) = blocks.session.as_mut()
            {
                let _ = session.close().await;
            }
        }
        result
    }

    async fn the_read_chunk(&mut self) -> Result<Option<Vec<u8>>, IntegrityManifestError> {
        if self.failed || self.served >= self.length {
            return Ok(None);
        }
        let index = self.next;
        if index > self.last {
            return Ok(None);
        }
        let block_start = u64::from(index) * self.evidence.block_size;
        let block_len = self.evidence.the_block_length(index);
        let bytes = if let Some(blocks) = self.pinned.as_mut() {
            match blocks.the_next_block().await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    self.failed = true;
                    return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                        expected: block_len,
                        found: 0,
                    }));
                }
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        } else {
            // The WHOLE block, through a native range read with the trusted
            // length fixed at open: a source that moved is a verdict before
            // the block's bytes.
            let mut session = self
                .store
                .open_read(
                    &self.digest,
                    ReadRequest {
                        range: Some(ReadRange {
                            offset: block_start,
                            length: block_len,
                        }),
                        expected_length: Some(self.trusted_length),
                    },
                )
                .await?;
            self.origin.observe(session.read_origin());
            let mut hasher = Sha256::new();
            let mut bytes: Vec<u8> = Vec::with_capacity(block_len as usize);
            loop {
                match session.next_chunk().await {
                    Ok(Some(chunk)) => {
                        if chunk.len() > READ_CHUNK_CEILING_BYTES
                            || chunk.len() as u64 > block_len - bytes.len() as u64
                        {
                            let _ = session.close().await;
                            return Err(BlobError::LengthMismatch {
                                expected: block_len,
                                found: bytes.len() as u64 + chunk.len() as u64,
                            }
                            .into());
                        }
                        hasher.update(&chunk);
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = session.close().await;
                        self.failed = true;
                        return Err(error.into());
                    }
                }
            }
            let _ = session.close().await;
            if bytes.len() as u64 != block_len {
                self.failed = true;
                return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                    expected: block_len,
                    found: bytes.len() as u64,
                }));
            }
            // The COMPLETE block checks against the sealed table BEFORE any
            // of its bytes is emitted.
            let sealed: [u8; 32] = hasher.finalize().into();
            let expected = self
                .evidence
                .block_hashes
                .get(index as usize)
                .copied()
                .ok_or_else(|| {
                    IntegrityManifestError::Corrupted(format!(
                        "the window touches block {index} and the manifest does not name it"
                    ))
                })?;
            if sealed != expected {
                self.failed = true;
                return Err(IntegrityManifestError::BlockCorrupted { index });
            }
            bytes
        };
        if bytes.len() as u64 != block_len {
            self.failed = true;
            return Err(IntegrityManifestError::Store(BlobError::LengthMismatch {
                expected: block_len,
                found: bytes.len() as u64,
            }));
        }
        if index == self.last {
            if let Some(mut blocks) = self.pinned.take()
                && let Some(session) = blocks.session.as_mut()
            {
                session.close().await?;
            }
        }
        self.next = index + 1;
        // The window's part of this verified block.
        let from = self.offset.max(block_start) - block_start;
        let to = (self.offset + self.length).min(block_start + block_len) - block_start;
        let mut chunk = bytes;
        chunk.drain(..from as usize);
        chunk.truncate((to - from) as usize);
        self.served += chunk.len() as u64;
        Ok(Some(chunk))
    }

    /// How many bytes of the window have been served.
    pub fn the_bytes_served(&self) -> u64 {
        self.served
    }
}

impl std::fmt::Debug for VerifiedWindowStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedWindowStream")
            .field("offset", &self.offset)
            .field("length", &self.length)
            .field("block_size", &self.evidence.block_size)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod usage_origin_tests {
    use super::*;
    use crate::blob::{
        BlobReadSession, BlobWriteSession, InMemoryBlobStore, ReadOrigin, ReadPolicy,
        ReadSessionInfo,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct OriginSession {
        inner: Box<dyn BlobReadSession>,
        origin: ReadOrigin,
        fail_close: bool,
    }

    #[async_trait::async_trait]
    impl BlobReadSession for OriginSession {
        fn the_info(&self) -> &ReadSessionInfo {
            self.inner.the_info()
        }
        fn read_origin(&self) -> ReadOrigin {
            self.origin
        }
        async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
            self.inner.next_chunk().await
        }
        fn bytes_read(&self) -> u64 {
            self.inner.bytes_read()
        }
        async fn close(&mut self) -> Result<(), BlobError> {
            self.inner.close().await?;
            if self.fail_close {
                return Err(BlobError::Unavailable("the pinned close failed".into()));
            }
            Ok(())
        }
    }

    struct AlternatingStore {
        inner: InMemoryBlobStore,
        opens: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl BlobStore for AlternatingStore {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }
        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            self.inner.get(digest).await
        }
        async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
            self.inner.exists(digest).await
        }
        async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
            self.inner.begin().await
        }
        async fn get_with(
            &self,
            digest: &ContentDigest,
            policy: ReadPolicy,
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
            let inner = self.inner.open_read(digest, request).await?;
            let origin = if self.opens.fetch_add(1, Ordering::SeqCst) == 0 {
                ReadOrigin::HotCache
            } else {
                ReadOrigin::Underlying
            };
            Ok(Box::new(OriginSession {
                inner,
                origin,
                fail_close: false,
            }))
        }
        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }
    }

    #[tokio::test]
    async fn a_failed_pinned_close_is_terminal_and_never_reopens_a_source() {
        let store = Arc::new(AlternatingStore {
            inner: InMemoryBlobStore::empty(),
            opens: AtomicUsize::new(0),
        });
        let content = vec![7u8; 1024];
        let digest = store.put(&content).await.unwrap();
        let manifest = IntegrityManifest {
            version: crate::integrity_manifest::MANIFEST_VERSION,
            algorithm: 1,
            block_size: 1024,
            total_length: 1024,
            blob_digest: digest.clone(),
            block_hashes: vec![Sha256::digest(&content).into()],
        };
        let inner = store
            .open_read(&digest, ReadRequest::default())
            .await
            .unwrap();
        let session = Box::new(OriginSession {
            inner,
            origin: ReadOrigin::Underlying,
            fail_close: true,
        });
        let mut window =
            VerifiedWindowStream::new(store.clone(), digest, 1024, manifest.clone(), 0, 1024);
        window.pinned = Some(VerifiedBlockStream::new(session, manifest, 1024));
        assert!(matches!(
            window.the_next_chunk().await,
            Err(IntegrityManifestError::Store(BlobError::Unavailable(_)))
        ));
        assert!(window.the_next_chunk().await.unwrap().is_none());
        assert_eq!(store.opens.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_pinned_window_does_not_reserve_the_next_block_before_demand() {
        for block_size in [1024usize, 80 * 1024] {
            let store = Arc::new(AlternatingStore {
                inner: InMemoryBlobStore::empty(),
                opens: AtomicUsize::new(0),
            });
            let content = vec![7u8; block_size * 2];
            let digest = store.put(&content).await.unwrap();
            let hash: [u8; 32] = Sha256::digest(&content[..block_size]).into();
            let length = content.len() as u64;
            let manifest = IntegrityManifest {
                version: crate::integrity_manifest::MANIFEST_VERSION,
                algorithm: 1,
                block_size: block_size as u64,
                total_length: length,
                blob_digest: digest.clone(),
                block_hashes: vec![hash, hash],
            };
            let session = store
                .open_read(&digest, ReadRequest::default())
                .await
                .unwrap();
            let mut window = VerifiedWindowStream::new(
                store.clone(),
                digest,
                length,
                manifest.clone(),
                0,
                length,
            );
            window.pinned = Some(VerifiedBlockStream::new(session, manifest, length));
            let first = window.the_next_chunk().await.unwrap().unwrap();
            assert_eq!(first, content[..block_size]);
            let retained = window.pinned.as_ref().unwrap().block.capacity();
            assert_eq!(
                retained, 0,
                "the returned block must not coexist with a preallocated next block"
            );
            let second = window.the_next_chunk().await.unwrap().unwrap();
            assert_eq!(second, content[block_size..]);
            assert!(
                second.capacity() <= block_size,
                "block size {block_size}: returned payload capacity {} exceeds the block budget",
                second.capacity()
            );
            assert!(window.the_next_chunk().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn usage_origin_tracks_mixed_verified_window_sessions() {
        let store = Arc::new(AlternatingStore {
            inner: InMemoryBlobStore::empty(),
            opens: AtomicUsize::new(0),
        });
        let content = vec![7u8; 2048];
        let digest = store.put(&content).await.unwrap();
        let hash: [u8; 32] = Sha256::digest(&content[..1024]).into();
        let manifest = IntegrityManifest {
            version: crate::integrity_manifest::MANIFEST_VERSION,
            algorithm: 1,
            block_size: 1024,
            total_length: 2048,
            blob_digest: digest.clone(),
            block_hashes: vec![hash, hash],
        };
        let mut window = VerifiedWindowStream::new(store, digest, 2048, manifest, 0, 2048);
        let origin = window.origin_tracker();
        assert_eq!(origin.origin(), ReadOrigin::Unknown);
        assert_eq!(window.the_next_chunk().await.unwrap().unwrap().len(), 1024);
        assert_eq!(origin.origin(), ReadOrigin::HotCache);
        assert_eq!(window.the_next_chunk().await.unwrap().unwrap().len(), 1024);
        assert_eq!(origin.origin(), ReadOrigin::Mixed);
        assert!(window.the_next_chunk().await.unwrap().is_none());
    }
}
