//! HSP-413 (LST-08B): the maintenance moves content, it does not retain it.
//!
//! A deterministic witness over content of several MiB, against stores that
//! COUNT what the maintenance asks them for:
//!
//! - in the baseline, the repair and the migration materialize the whole
//!   object with a single `get`: the counter shows one GET per size of the
//!   object (the retained bytes are the size of the object);
//! - with the bounded transfer, the only request to the source is a
//!   continuous read session (bounded chunks), the hash is computed
//!   incrementally and no retained byte depends on the size of the object.
//!
//! The focal cases of corruption and cancellation follow the style of
//! HSP-322/325/144, offline and with test stores: a lying source is
//! refused and the store stays exactly as it was; a source that hangs
//! times out and leaves no partial references (neither a published blob
//! nor a staging).

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hodei_artifacts_api::recovery::{
    MigrateError, Migrator, Moved, RepairError, RepairOutcome, Repairer, Was,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy,
    ReadRequest, ReadSessionInfo,
};
use hodei_hub::reclaim::{BlobReclaim, ConditionalBlob};
use tempfile::TempDir;

/// Several MiB: above any session chunk, so that a single GET per object
/// is distinguishable from a session in chunks.
const CONTENT_SIZE: usize = 5 * 1024 * 1024;
/// The ceiling of the transfer under test: above the content.
const CEILING: u64 = 16 * 1024 * 1024;

/// Deterministic content with variation: `size` bytes nobody seeds by hand,
/// so the digest is not the digest of an obvious seed.
fn the_content(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    let mut state: u64 = 0x243F6A8885A308D3;
    while bytes.len() < size {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    bytes
}

/// A store that counts what the maintenance asks it for: whole GETs (with
/// the bytes they materialize), open read sessions and Range reads. The rest
/// is delegated to the wrapped store.
struct CountingStore {
    inner: FileBlobStore,
    gets: AtomicU64,
    materialized: AtomicU64,
    opens: AtomicU64,
    ranges: AtomicU64,
}

impl CountingStore {
    fn counting(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
            materialized: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            ranges: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    fn the_materialized(&self) -> u64 {
        self.materialized.load(Ordering::SeqCst)
    }

    fn the_opens(&self) -> u64 {
        self.opens.load(Ordering::SeqCst)
    }

    fn the_ranges(&self) -> u64 {
        self.ranges.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let bytes = self.inner.get(digest).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let bytes = self.inner.get_with(digest, policy).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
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
        self.ranges.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// A source that answers with bytes that do not hash to the digest, without
/// saying so --the lying source of HSP-322f--, now also through a read
/// session: the session serves the lie and the incremental hash catches it.
struct LyingSource {
    inner: FileBlobStore,
    wrong: Vec<u8>,
}

/// The session that serves the lie once: the bytes do not hash to the digest
/// of their name.
struct LyingReadSession {
    info: ReadSessionInfo,
    wrong: Vec<u8>,
    served: bool,
}

#[async_trait]
impl BlobReadSession for LyingReadSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.served {
            return Ok(None);
        }
        self.served = true;
        Ok(Some(bytes::Bytes::from(self.wrong.clone())))
    }

    fn bytes_read(&self) -> u64 {
        if self.served {
            self.wrong.len() as u64
        } else {
            0
        }
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        Ok(())
    }
}

#[async_trait]
impl BlobStore for LyingSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        Ok(self.wrong.clone())
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        Ok(self.wrong.clone())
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
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let length = self.wrong.len() as u64;
        Ok(Box::new(LyingReadSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: length,
                offset: 0,
                length,
            },
            wrong: self.wrong.clone(),
            served: false,
        }))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// A source that never answers for the digest it was told to hang on, like
/// a fallen network: GETs, sessions and Ranges wait forever; the metadata
/// answers.
struct StallingSource {
    inner: FileBlobStore,
    stall: Mutex<Option<String>>,
}

impl StallingSource {
    async fn maybe_stall(&self, digest: &ContentDigest) {
        let stalled = self
            .stall
            .lock()
            .expect("el bloqueo no está envenenado")
            .clone();
        if stalled.as_deref() == Some(digest.value.as_str()) {
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl BlobStore for StallingSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.maybe_stall(digest).await;
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.maybe_stall(digest).await;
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
        self.maybe_stall(digest).await;
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.maybe_stall(digest).await;
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// How many files a directory holds, or zero when it does not exist.
fn the_count_of(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// HSP-413 AC#1/AC#2: the repair of a corrupted blob of several MiB asks
/// the source for a single continuous session and never materializes the
/// object with a `get`. In the baseline the counter shows the whole GET;
/// with the bounded transfer, zero.
#[tokio::test]
async fn the_repair_moves_the_source_in_one_session_and_never_gets_the_whole_object() {
    let content = the_content(CONTENT_SIZE);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    // The blob is damaged in place, the way HSP-322 damages it.
    std::fs::write(cas.the_path_of(&digest), b"rot that is not the content")
        .expect("the blob is damaged");

    let counted = CountingStore::counting(source);
    let repairer = Repairer::new(cas.clone(), counted.clone(), CEILING)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await.expect("the repair succeeds");

    match outcome {
        RepairOutcome::Repaired {
            was,
            quarantined,
            bytes_written,
            ..
        } => {
            assert_eq!(was, Was::Corrupt, "the blob was damaged");
            assert!(quarantined, "the damaged version is kept for forensics");
            assert_eq!(bytes_written, content.len() as u64);
        }
        other => panic!("expected a repaired receipt, got {other:?}"),
    }
    assert_eq!(
        counted.the_gets(),
        0,
        "el mantenimiento no materializa el objeto con un get"
    );
    assert_eq!(
        counted.the_opens(),
        1,
        "una única sesión de lectura continua sobre la fuente"
    );
    assert_eq!(
        counted.the_materialized(),
        0,
        "ningún byte retenido depende del tamaño del objeto"
    );
    assert_eq!(
        counted.the_ranges(),
        0,
        "ni un Range por bloque: la verificación no emite Ranges"
    );
    cas.verify(&digest)
        .await
        .expect("the blob verifies after the repair");
    assert!(
        the_count_of(&tmp.path().join("cas").join("quarantine")) > 0,
        "the damaged version is kept under a quarantine name"
    );
}

/// HSP-413 AC#1/AC#2: the migration of a blob of several MiB asks the origin
/// for a single continuous session and never materializes the object with a
/// `get`; the destination stays verified and the origin is retained.
#[tokio::test]
async fn the_migration_moves_the_origin_in_one_session_and_never_gets_the_whole_object() {
    let content = the_content(CONTENT_SIZE);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let counted = CountingStore::counting(source);
    let migrator = Migrator::new(counted.clone(), destination.clone(), CEILING, 4 * CEILING);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(report.migrated, 1, "one digest migrated");
    assert!(report.source_retained, "the origin is never deleted");
    assert_eq!(
        report.entries[0].moved,
        Moved::Migrated {
            bytes: content.len() as u64
        }
    );
    assert_eq!(
        counted.the_gets(),
        0,
        "el mantenimiento no materializa el objeto con un get"
    );
    assert_eq!(
        counted.the_opens(),
        1,
        "una única sesión de lectura continua sobre el origen"
    );
    assert_eq!(
        counted.the_materialized(),
        0,
        "ningún byte retenido depende del tamaño del objeto"
    );
    assert_eq!(
        counted.the_ranges(),
        0,
        "ni un Range por bloque: la verificación no emite Ranges"
    );
    destination
        .verify(&digest)
        .await
        .expect("the destination holds verified bytes");
    counted
        .verify(&digest)
        .await
        .expect("the origin is retained and still verifies");
}

/// HSP-413 AC#2, focal case of corruption (style HSP-322f): a source that
/// lies is refused with `SourceMismatch` and the store stays exactly as it
/// was --the damaged blob stays damaged, nothing is quarantined and nothing
/// is published.
#[tokio::test]
async fn a_lying_source_is_refused_and_the_store_is_left_exactly_as_it_was() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let lying = LyingSource {
        inner: source,
        wrong: b"bytes that are not the content".to_vec(),
    };
    let repairer = Repairer::new(cas.clone(), Arc::new(lying), CEILING)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::SourceMismatch),
        "a source that lies is refused, never written"
    );
    let still = std::fs::read(cas.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined: no publication was ever close"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// HSP-413 AC#3, focal case of cancellation (style HSP-322f): a source that
/// hangs times out and leaves no partial references --neither a blob
/// published under the digest nor a half write in the staging.
#[tokio::test]
async fn a_stalled_source_times_out_and_leaves_no_partial_reference() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    // The blob is absent from the CAS: the repair has something to do.

    let stalling = StallingSource {
        inner: source,
        stall: Mutex::new(Some(digest.value.clone())),
    };
    let repairer = Repairer::new(cas.clone(), Arc::new(stalling), CEILING)
        .with_io_timeout(Duration::from_millis(300));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::TimedOut),
        "a hung source times out, never a guess"
    );
    assert!(
        !cas.the_path_of(&digest).exists(),
        "nothing was published under the digest"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// HSP-413 AC#2, focal case of corruption in the migration (style
/// HSP-322h): a damaged origin is reported as `SourceCorrupt` and is never
/// copied to the destination; the destination stays empty and the origin is
/// retained.
#[tokio::test]
async fn a_damaged_origin_is_never_copied_to_the_destination() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");
    // The origin is damaged in place: the same length, other bytes.
    std::fs::write(source.the_path_of(&digest), vec![0xA5; content.len()])
        .expect("the origin is damaged");

    let counted = CountingStore::counting(source);
    let migrator = Migrator::new(counted.clone(), destination.clone(), CEILING, 4 * CEILING);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::SourceCorrupt,
        "a damaged origin is reported, never copied"
    );
    assert_eq!(report.pending, 1, "the digest stays pending");
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing was written to the destination"
    );
    assert_eq!(
        counted.the_gets(),
        0,
        "el mantenimiento no materializa el objeto con un get"
    );
    assert_eq!(the_count_of(&destination.the_staging_dir()), 0);
}

/// HSP-413 AC#3: the reservation yields --an account already in migration does
/// not get a second place-- and the per-request ceiling is kept: what does
/// not fit is deferred, it is never copied over the limit.
#[tokio::test]
async fn the_reservation_yields_and_the_request_ceiling_defers_what_does_not_fit() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    // A request ceiling below the blob: it does not fit, it is deferred.
    let migrator = Migrator::new(Arc::new(source), destination.clone(), CEILING, 64);
    let first = migrator.reserve("acme").expect("the first place");
    let second = migrator.reserve("acme");
    assert_eq!(
        second.err(),
        Some(MigrateError::Busy),
        "one migration per account"
    );

    let report = migrator
        .migrate(&first, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::Deferred,
        "what does not fit the request ceiling is deferred, never copied"
    );
    assert!(!destination.the_path_of(&digest).exists());
    drop(first);
    // The returned place allows another migration of the same account.
    let again = migrator.reserve("acme");
    assert!(
        again.is_ok(),
        "the place comes back when the reservation is dropped"
    );
}

#[derive(Clone, Default)]
struct RepairFailureScopes(Arc<Mutex<Vec<Vec<u64>>>>);

struct RepairMessage(bool);

impl tracing::field::Visit for RepairMessage {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}") == "the repair could not measure the blob";
        }
    }
}

impl<S> tracing_subscriber::Layer<S> for RepairFailureScopes
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut message = RepairMessage(false);
        event.record(&mut message);
        if event.metadata().target() == "hodei_artifacts_api::recovery::repair"
            && *event.metadata().level() == tracing::Level::ERROR
            && message.0
        {
            let scope = context
                .event_scope(event)
                .into_iter()
                .flatten()
                .map(|span| span.id().into_u64())
                .collect();
            self.0.lock().unwrap().push(scope);
        }
    }
}

// Only the selected length call fails; all other operations use the real
// filesystem store, so the event is emitted by Inner::run itself.
struct RepairFixtureStore {
    inner: FileBlobStore,
    fail_length: bool,
    entered: Option<Arc<tokio::sync::Notify>>,
    release: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl BlobStore for RepairFixtureStore {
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
        if self.fail_length {
            return Err(BlobError::Unavailable("fixture length failure".into()));
        }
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
        if let (Some(entered), Some(release)) = (&self.entered, &self.release) {
            entered.notify_one();
            release.notified().await;
        }
        self.inner.open_read(digest, request).await
    }
    fn opens_read_sessions(&self) -> bool {
        true
    }
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn repair_failure_event_retains_the_original_span_across_spawn() {
    use tracing::Instrument;
    use tracing_subscriber::prelude::*;

    let tmp = TempDir::new().unwrap();
    let failing = RepairFixtureStore {
        inner: FileBlobStore::new(tmp.path().join("cas")).unwrap(),
        fail_length: true,
        entered: None,
        release: None,
    };
    let source = FileBlobStore::new(tmp.path().join("source")).unwrap();
    let repairer = Repairer::new(Arc::new(failing), Arc::new(source), CEILING);
    let events = RepairFailureScopes::default();
    let subscriber = tracing_subscriber::registry().with(events.clone());
    // The local subscriber remains installed on this single runtime thread, so
    // an unparented event is still recorded and cannot masquerade as success.
    let _guard = tracing::subscriber::set_default(subscriber);
    let span = tracing::info_span!("repair_request", request_id = "repair-fixture");
    let expected = span.id().expect("enabled span").into_u64();
    let digest = ContentDigest::of_bytes(b"context fixture");
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        repairer.repair(&digest).instrument(span),
    )
    .await
    .expect("failing repair finishes");
    assert_eq!(result, Err(RepairError::StoreFailed));
    let captured = events.0.lock().unwrap();
    assert_eq!(
        captured.len(),
        1,
        "Inner::run must emit the real failure event"
    );
    assert!(
        captured[0].contains(&expected),
        "failure event lost the exact caller span: {captured:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn caller_cancellation_does_not_cancel_an_inflight_repair() {
    let tmp = TempDir::new().unwrap();
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).unwrap());
    let source = FileBlobStore::new(tmp.path().join("source")).unwrap();
    let content = the_content(4096);
    let digest = source.put(&content).await.unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let source = Arc::new(RepairFixtureStore {
        inner: source,
        fail_length: false,
        entered: Some(entered.clone()),
        release: Some(release.clone()),
    });
    // Only the repair's Inner owns this source after the caller is cancelled.
    let source_lifetime = Arc::downgrade(&source);
    let repairer = Arc::new(
        Repairer::new(cas.clone(), source, CEILING).with_io_timeout(Duration::from_secs(5)),
    );
    let task_repairer = repairer.clone();
    let task_digest = digest.clone();
    let caller = tokio::spawn(async move { task_repairer.repair(&task_digest).await });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("source opened");
    caller.abort();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), caller)
            .await
            .expect("caller cancellation finishes")
            .unwrap_err()
            .is_cancelled()
    );
    drop(repairer);
    assert!(
        source_lifetime.upgrade().is_some(),
        "detached repair still owns its source"
    );
    release.notify_one();
    // The JoinHandle is intentionally detached by the public API. The source
    // is owned only by Inner, so its release observes the end of that work's
    // resource lifetime, not a direct observation of the task's JoinHandle.
    tokio::time::timeout(Duration::from_secs(8), async {
        while source_lifetime.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("detached repair releases its source");
    let read = tokio::time::timeout(Duration::from_secs(3), cas.get(&digest))
        .await
        .expect("verified read finishes")
        .expect("repaired blob verifies");
    assert_eq!(read, content);
    let source = FileBlobStore::new(tmp.path().join("source")).unwrap();
    let retry =
        Repairer::new(cas, Arc::new(source), CEILING).with_io_timeout(Duration::from_secs(5));
    let outcome = tokio::time::timeout(Duration::from_secs(8), retry.repair(&digest))
        .await
        .expect("second repair finishes")
        .unwrap();
    assert_eq!(outcome, RepairOutcome::AlreadySound);
}
