//! The read route: how the store fetches a content, how it settles its
//! length and how it proves its bytes.
//!
//! The route has ONE reason to change: the meaning of "what the object
//! store says about a content" -- what a GET may be trusted for, what a
//! header may be trusted for, and what a read session may serve. Before
//! the seam, those rules were written inside the store file, next to
//! the write session and to the reaper, and a change of the read
//! semantics had to be hunted down among them.
//!
//! What lives here:
//!
//! - the three requests the route spends -- the HEAD, the GET and the
//!   GET that opens a session -- and the translation of the service's
//!   answers into the store's vocabulary (`NotFound`, `Unavailable`,
//!   `LengthMismatch`);
//! - the verification by the BYTES: one streamed GET, the SHA-256
//!   computed inside that pass and the length settled against what the
//!   response declared, so the content is judged by what it holds and
//!   never by what the server wrote about it;
//! - the read session: the body of ONE GET, consumed in parts, so the
//!   process never holds the content whole.
//!
//! The route counts what it spends in the read route's counters, and
//! the counters live in their own module. The store keeps the port
//! (`BlobStore` and `BlobReadSession`); this module owns the route
//! behind it.

use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobError, BlobReadSession, ReadSessionInfo};
use sha2::{Digest, Sha256};

use crate::observability::ReadRouteCounters;
use crate::store::{S3BlobStore, hex_of, is_not_found};

impl S3BlobStore {
    /// The blob header: length and date, or `NotFound`.
    pub(crate) async fn head(&self, digest: &ContentDigest) -> Result<Option<u64>, BlobError> {
        // The HEAD is counted at the attempt: an operation spent,
        // whatever its verdict.
        self.read_counters.the_head();
        match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(self.the_key_of(digest))
            .send()
            .await
        {
            Ok(head) => Ok(head.content_length.map(|l| l.max(0) as u64)),
            Err(error) if is_not_found(&error) => Err(BlobError::NotFound),
            Err(error) => Err(Self::unavailable("look up the content", error)),
        }
    }

    /// Read the content, whole or by range.
    pub(crate) async fn read(
        &self,
        digest: &ContentDigest,
        range: Option<&str>,
    ) -> Result<Vec<u8>, BlobError> {
        let mut request = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(self.the_key_of(digest));
        if let Some(range) = range {
            request = request.range(range);
        }
        // The GET is counted at the attempt, whole or ranged: an
        // operation spent, whatever its verdict.
        if range.is_some() {
            self.read_counters.the_range_get();
        } else {
            self.read_counters.the_get();
        }
        let got = match request.send().await {
            Ok(got) => got,
            Err(error) if is_not_found(&error) => return Err(BlobError::NotFound),
            Err(error) => return Err(Self::unavailable("read the content", error)),
        };
        let body = got
            .body
            .collect()
            .await
            .map_err(|error| Self::unavailable("stream the content", error))?;
        let bytes = body.into_bytes();
        // Counted when the body is collected, BEFORE the Verify verdict: a
        // corrupted GET still reports its bytes here even though the caller
        // receives none (the refusal is counted apart as an integrity
        // failure).
        self.read_counters.the_bytes_served(bytes.len() as u64);
        Ok(bytes.to_vec())
    }

    /// The one GET of a read session, whole or ranged. The body is NOT
    /// collected: it goes to the session as the transport's own stream,
    /// and the session consumes it in parts. A range the server cannot
    /// satisfy at all (an offset past the end) comes back as the
    /// unsatisfiable-range failure, with the length that was asked.
    pub(crate) async fn get_the_object(
        &self,
        digest: &ContentDigest,
        range: Option<&str>,
        asked_length: Option<u64>,
    ) -> Result<GetObjectOutput, BlobError> {
        let mut request = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(self.the_key_of(digest));
        if let Some(range) = range {
            request = request.range(range);
        }
        // The session's GET is counted at the attempt, whole or ranged.
        if range.is_some() {
            self.read_counters.the_range_get();
        } else {
            self.read_counters.the_get();
        }
        match request.send().await {
            Ok(got) => Ok(got),
            Err(error) if is_not_found(&error) => Err(BlobError::NotFound),
            Err(error)
                if (range.is_some()
                    && error
                        .raw_response()
                        .is_some_and(|response| response.status().as_u16() == 416))
                    || ProvideErrorMetadata::code(&error) == Some("InvalidRange")
                    || ProvideErrorMetadata::code(&error) == Some("InvalidArgument") =>
            {
                self.read_counters.the_integrity_failure();
                Err(BlobError::LengthMismatch {
                    expected: asked_length.unwrap_or(0),
                    found: 0,
                })
            }
            Err(error) => Err(Self::unavailable("read the content", error)),
        }
    }

    /// The digest of the content at its own key, proven over ONE
    /// streamed GET: the transport's own buffers, never the object
    /// whole. The body is consumed chunk by chunk, the SHA-256 is
    /// computed inside that pass and the length is settled against the
    /// content-length the response declared -- a body that ends short
    /// or runs long is a length lie, and the content's verdict is not
    /// taken from it.
    ///
    /// This is the verification the store offers: it settles the
    /// content by its BYTES, never by what the server wrote about it.
    /// The verification starts a hasher, and the start is counted like
    /// every other one.
    pub(crate) async fn verify_the_content_by_stream(
        &self,
        digest: &ContentDigest,
    ) -> Result<(), BlobError> {
        let key = self.the_key_of(digest);
        // The GET is counted at the attempt, whatever its verdict.
        self.read_counters.the_get();
        let got = match self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(got) => got,
            Err(error) if is_not_found(&error) => return Err(BlobError::NotFound),
            Err(error) => return Err(Self::unavailable("read the content", error)),
        };
        let declared = got.content_length.map(|length| length.max(0) as u64);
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
                    return Err(Self::unavailable("stream the content", error));
                }
            }
        }
        if let Some(declared) = declared
            && streamed != declared
        {
            self.read_counters.the_integrity_failure();
            return Err(BlobError::LengthMismatch {
                expected: declared,
                found: streamed,
            });
        }
        let found = ContentDigest::sha256(hex_of(&hasher.finalize()));
        if found != *digest {
            self.read_counters.the_integrity_failure();
            return Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            });
        }
        Ok(())
    }
}

/// The range a response declares -- `bytes=start-end/total`, and the
/// shape real S3 serves, `bytes start-end/total` -- as the three numbers.
/// Anything else --the `*` forms, a shape the server invented-- does not
/// parse, and what does not declare itself is not served.
pub(crate) fn the_content_range_of(header: &str) -> Option<(u64, u64, u64)> {
    let rest = header
        .trim()
        .strip_prefix("bytes")?
        .trim_start_matches(['=', ' ']);
    let (inclusive, total) = rest.split_once('/')?;
    let (start, end) = inclusive.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let end = end.trim().parse().ok()?;
    let total = total.trim().parse().ok()?;
    Some((start, end, total))
}

/// A native read in progress over the object store.
///
/// The session owns the body of the **one** GET its store spent at open:
/// the transport's own stream, consumed part by part, so the process
/// never holds the blob whole. Response headers declare the requested
/// range before the first byte; body length is checked through its end.
/// A consistent but dishonest response is not detected by these checks:
/// the session does not verify the digest.
pub(crate) struct S3BlobReadSession {
    info: ReadSessionInfo,
    stream: Option<ByteStream>,
    range_stall_timeout: Option<Duration>,
    /// The read route's counters: the bytes the session
    /// delivers are served bytes, and a length lie it refuses is an
    /// observable integrity failure.
    counters: Arc<ReadRouteCounters>,
    read: u64,
    open: bool,
}

impl S3BlobReadSession {
    /// A session over the body of ONE GET: the interval the response
    /// declared, the body itself, the grace the transport allows on a
    /// stalled body and the route's counters. The store asks for the
    /// session; the seam owns its shape.
    pub(crate) fn new(
        info: ReadSessionInfo,
        stream: Option<ByteStream>,
        range_stall_timeout: Option<Duration>,
        counters: Arc<ReadRouteCounters>,
    ) -> Self {
        Self {
            info,
            stream,
            range_stall_timeout,
            counters,
            read: 0,
            open: true,
        }
    }
}

async fn read_body_chunk(
    stream: &mut ByteStream,
    timeout: Option<Duration>,
) -> Result<Option<Bytes>, BlobError> {
    let next = async {
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) if chunk.is_empty() => continue,
                result => break result,
            }
        }
    };
    let result = match timeout {
        Some(grace) => tokio::time::timeout(grace, next).await.map_err(|_| {
            S3BlobStore::unavailable(
                "stream the content",
                "the response body stalled beyond the grace period",
            )
        })?,
        None => next.await,
    };
    result.map_err(|error| S3BlobStore::unavailable("stream the content", error))
}

#[async_trait::async_trait]
impl BlobReadSession for S3BlobReadSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        if self.read == self.info.length {
            return Ok(None);
        }
        let stream = match self.stream.as_mut() {
            Some(stream) => stream,
            // An open session with bytes still owed and no body is a half
            // state that must not exist: if it does, it is closed.
            None => {
                self.open = false;
                return Err(BlobError::SessionClosed);
            }
        };
        match read_body_chunk(stream, self.range_stall_timeout).await {
            Ok(Some(chunk)) => {
                let next_read = self.read.saturating_add(chunk.len() as u64);
                if next_read > self.info.length {
                    // The transport served more than the interval it
                    // declared: a length lie. It is not served.
                    self.counters.the_integrity_failure();
                    let error = BlobError::LengthMismatch {
                        expected: self.info.length,
                        found: next_read,
                    };
                    self.open = false;
                    self.stream = None;
                    return Err(error);
                }
                if next_read == self.info.length {
                    let end = read_body_chunk(stream, self.range_stall_timeout).await;
                    match end {
                        Ok(None) => {}
                        Ok(Some(extra)) => {
                            self.counters.the_integrity_failure();
                            self.open = false;
                            self.stream = None;
                            return Err(BlobError::LengthMismatch {
                                expected: self.info.length,
                                found: next_read.saturating_add(extra.len() as u64),
                            });
                        }
                        Err(error) => {
                            self.open = false;
                            self.stream = None;
                            return Err(error);
                        }
                    }
                    self.stream = None;
                }
                self.read = next_read;
                // The bytes the caller receives are the served bytes.
                self.counters.the_bytes_served(chunk.len() as u64);
                Ok(Some(chunk))
            }
            // The transport closed cleanly before the promised length: a
            // short response is a length lie, and it is named as such.
            Ok(None) => {
                self.counters.the_integrity_failure();
                let error = BlobError::LengthMismatch {
                    expected: self.info.length,
                    found: self.read,
                };
                self.open = false;
                Err(error)
            }
            Err(error) => {
                self.open = false;
                self.stream = None;
                Err(error)
            }
        }
    }

    fn bytes_read(&self) -> u64 {
        self.read
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.open = false;
        self.stream = None;
        Ok(())
    }
}
