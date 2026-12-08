//! The local hot cache of verified content, by digest (HSP-416, LST-13).
//!
//! # What it is
//!
//! An OPT-IN decorator of [`BlobStore`] that keeps **already verified
//! content** on a local ephemeral disk — an NVMe mount or a Kubernetes
//! `emptyDir` — under a byte quota, so the second read of a digest is
//! served locally and the content authority is paid once. It reuses the
//! idea the platform discarded with HSP-148, in the era before the
//! single integrity policy (HSP-405) existed; it does not revive its
//! benchmark.
//!
//! # Where it sits
//!
//! It sits **behind the verified reader**, never in front of it: the
//! composition mounts it as the store the strict reader of HSP-405
//! wraps. That order is what keeps the guarantees intact:
//!
//! - The authorization and trust verdicts of a request are taken BEFORE
//!   any store is touched, and the cache is only a store: it holds no
//!   permission, no grant, no decision. A revoked principal or a
//!   revoked grant never reaches it — with a hit or without one —
//!   because the request is refused before the first byte of any store
//!   is asked for.
//! - The strict reader re-verifies every byte it serves anyway; the
//!   cache cannot weaken that promise, it can only make the bytes
//!   cheaper to obtain.
//!
//! # What is cached, and what is NEVER cached
//!
//! Cached: whole content whose digest this process recomputed and
//! checked — admitted on the verified read routes (`get`/`get_with(
//! Verify)`, and a pull-through `open_read` of the whole object whose
//! stream is hashed before it is published).
//!
//! Never cached: unverified reads (`ReadPolicy::Trust`), ranges (a
//! range cannot be digest-checked on its own, so a range miss is a
//! pass-through that admits nothing), the write route, the sidecars,
//! and — always — permission or trust metadata. The key of an entry is
//! a content digest and nothing else. The cache is not an authority of
//! data: losing it wholesale is turning cold, never an error and never
//! a durable loss.
//!
//! # How it learns of a higher-level revocation
//!
//! A digest names immutable bytes, so the only revocation that exists
//! AT this layer is deletion at the source (the serving-side
//! revocations — authorization and trust — are resolved per request
//! before any store is touched, and a cache hit cannot answer for
//! them). The mechanism is a **revalidation lease**: an entry carries
//! the moment of its last admission or revalidation, and a hit past the
//! lease asks the source whether the content is still there before it
//! is served (`exists`, one metadata ask). The source's `false` evicts
//! the entry and the read fails closed with `NotFound`.
//!
//! The declared limit: within the lease a deletion at the source can be
//! masked by a hit — the same shape as the trust admission lease of
//! HSP-146. The lease is configuration (`entry_lease`); `0` is the
//! strict profile where every hit revalidates and the answer to the
//! falsable question has NO window at all.
//!
//! # The bounds
//!
//! - Byte quota (`max_bytes`): the reserve never exceeds it. Admission
//!   over the quota evicts the least recently used entries until it
//!   fits; a single object larger than the quota is never cached.
//! - Entry bound (`max_entries`): the same eviction, counted by entry.
//! - Every admission is staged under the cache's own `tmp/` directory
//!   and published by rename: no partial entry is ever visible, a
//!   cancelled pull-through leaves nothing behind, and a boot cleans
//!   the temporaries of processes that died.
//!
//! # Failure behavior
//!
//! Every failure OF THE CACHE (a full disk, a vanished file, a rename
//! that cannot happen) degrades to **cold**: the read falls through to
//! the source, and the caller sees what it would have seen without the
//! cache. A cache failure is never surfaced as a read error while the
//! source can still answer, and never serves by itself what the source
//! says is not there.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use sha2::{Digest as DigestTrait, Sha256};
use tokio::sync::OnceCell;

use crate::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobReadSession, ReadPolicy,
    ReadRequest, ReadSessionInfo, WriteHashLedger,
};
use crate::reclaim::{BlobReclaim, ConditionalBlob};

/// The directory, inside the cache root, where admissions in progress
/// live. It is the cache's own staging: nothing here is ever an entry.
const TMP_DIR: &str = "tmp";

/// The age past which a boot may remove a temporary of the cache. A
/// write in progress belongs to a live process; the temporaries of a
/// process that died are the ones this margin is for.
const TEMP_MARGIN: Duration = Duration::from_secs(3600);

/// The shape of the cache: where it lives and how much it may take.
///
/// The defaults are the shipped shape: four gibibytes, sixty-five
/// thousand entries, a revalidation lease of five seconds — the same
/// order as the trust admission lease of HSP-146.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotCacheConfig {
    /// The directory of the cache. It is created if it is not there;
    /// it is NOT part of the durable CAS, and the deployment picks a
    /// disk whose loss is acceptable (NVMe mount, `emptyDir`).
    pub root: PathBuf,
    /// The byte quota of the reserve. The cache never holds more.
    pub max_bytes: u64,
    /// The entry bound. It bounds the index memory and the inodes.
    pub max_entries: usize,
    /// How long a hit may be served without asking the source whether
    /// the content is still there. `0` is the strict profile: every hit
    /// revalidates.
    pub entry_lease: Duration,
}

impl HotCacheConfig {
    /// The shipped shape over a directory.
    pub fn over(root: PathBuf) -> Self {
        Self {
            root,
            max_bytes: 4 * 1024 * 1024 * 1024,
            max_entries: 65_536,
            entry_lease: Duration::from_secs(5),
        }
    }
}

/// What the index knows about one entry.
#[derive(Debug, Clone, Copy)]
struct EntryMeta {
    /// The size of the content, in bytes.
    size: u64,
    /// When the entry was admitted or last revalidated: the lease runs
    /// from here, and hits do NOT extend it.
    admitted: tokio::time::Instant,
    /// When the entry was last served or admitted: the eviction order.
    last_access: tokio::time::Instant,
    /// Open readers keep the backing file's storage allocated.
    active_readers: usize,
    /// The entry is unavailable to new readers and awaits its last close.
    evicted: bool,
}

/// The in-memory index of the entries on disk.
#[derive(Default)]
struct CacheState {
    /// By the digest value (lowercase hexadecimal).
    entries: HashMap<String, EntryMeta>,
    /// The sum of the sizes of the indexed entries.
    total_bytes: u64,
    /// Reservations held by admissions that have not been published yet.
    pending: HashMap<String, u64>,
    /// The bytes held by those reservations.
    pending_bytes: u64,
}

/// The shared core of the cache: the index, the quota and the
/// singleflight. The store and the sessions it opens hold the same
/// `Arc` of it, so the verdicts a session takes reach the same cache
/// instance the read used.
struct CacheCore {
    /// The cache's own copy of the shape it was built with.
    config: HotCacheConfig,
    /// The index of the entries on disk, with the byte accounting.
    state: Mutex<CacheState>,
    /// The misses in flight, by digest value: the singleflight.
    inflight: Mutex<HashMap<String, Arc<CacheFlightState>>>,
}

struct CacheFlightState {
    cell: OnceCell<Vec<u8>>,
    waiters: AtomicUsize,
}

struct CacheFlight {
    core: Arc<CacheCore>,
    value: String,
    flight: Arc<CacheFlightState>,
}

impl Drop for CacheFlight {
    fn drop(&mut self) {
        let mut inflight = self
            .core
            .inflight
            .lock()
            .expect("the singleflight is not poisoned");
        if self.flight.waiters.fetch_sub(1, Ordering::AcqRel) == 1
            && inflight
                .get(&self.value)
                .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
        {
            inflight.remove(&self.value);
        }
    }
}

impl CacheCore {
    /// The index and the disk after the boot scan: what a previous
    /// life of the cache left on disk becomes entries again, the quota
    /// is re-applied, and the abandoned temporaries are removed.
    fn the_scan_of_boot(&self) {
        let now = tokio::time::Instant::now();
        let root = &self.config.root;
        let Ok(shards) = std::fs::read_dir(root) else {
            return;
        };
        for shard in shards.flatten() {
            if !is_a_shard_name(&shard.file_name().to_string_lossy()) {
                continue;
            }
            let Ok(shards_two) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            for shard_two in shards_two.flatten() {
                if !is_a_shard_name(&shard_two.file_name().to_string_lossy()) {
                    continue;
                }
                let Ok(files) = std::fs::read_dir(shard_two.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    let name = file.file_name().to_string_lossy().to_string();
                    if !is_a_digest_name(&name) {
                        continue;
                    }
                    let Ok(metadata) = file.metadata() else {
                        continue;
                    };
                    {
                        let mut state = self.state.lock().expect("the cache index is not poisoned");
                        state.entries.insert(
                            name.clone(),
                            EntryMeta {
                                size: metadata.len(),
                                admitted: now,
                                last_access: now,
                                active_readers: 0,
                                evicted: false,
                            },
                        );
                        state.total_bytes += metadata.len();
                    }
                }
            }
        }
        // The reserve of a previous life may be over the quota this
        // life declares: the same eviction as always, oldest first.
        loop {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            if state.total_bytes <= self.config.max_bytes
                && state.entries.len() <= self.config.max_entries
            {
                break;
            }
            let Some((victim_key, _)) = state
                .entries
                .iter()
                .min_by_key(|(key, meta)| (meta.last_access, std::cmp::Reverse(key.as_str())))
                .map(|(key, meta)| (key.clone(), *meta))
            else {
                break;
            };
            let meta = state.entries.remove(&victim_key);
            if let Some(meta) = meta {
                state.total_bytes = state.total_bytes.saturating_sub(meta.size);
            }
            let _ = std::fs::remove_file(self.the_entry_path_of(&victim_key));
        }
        // The temporaries of a process that died: older than the margin
        // is nobody's write in progress.
        if let Ok(temps) = std::fs::read_dir(the_tmp_dir(root)) {
            for temp in temps.flatten() {
                let Ok(metadata) = temp.metadata() else {
                    continue;
                };
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                let age = std::time::SystemTime::now()
                    .duration_since(modified)
                    .unwrap_or(Duration::ZERO);
                if age > TEMP_MARGIN {
                    let _ = std::fs::remove_file(temp.path());
                }
            }
        }
    }

    /// Where the entry of a digest value lives, in the cache's own
    /// shards. It is NOT inside the durable CAS.
    fn the_entry_path_of(&self, value: &str) -> PathBuf {
        the_entry_path_of(&self.config.root, value)
    }

    fn the_entry_size(&self, value: &str) -> Option<u64> {
        self.state
            .lock()
            .expect("the cache index is not poisoned")
            .entries
            .get(value)
            .filter(|meta| !meta.evicted)
            .map(|meta| meta.size)
    }

    /// How many entries the cache holds and how many bytes they sum
    /// to: the shape of the reserve, for diagnostics and tests.
    fn the_entries(&self) -> (usize, u64) {
        let state = self.state.lock().expect("the cache index is not poisoned");
        (state.entries.len(), state.total_bytes)
    }

    /// Whether the cache's own temporaries are clean: no admission in
    /// progress left anything behind.
    fn the_cache_is_clean(&self) -> bool {
        std::fs::read_dir(the_tmp_dir(&self.config.root))
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true)
    }

    /// Whether the entry is present and inside its revalidation lease.
    fn the_entry_is_fresh(&self, value: &str) -> Option<bool> {
        let state = self.state.lock().expect("the cache index is not poisoned");
        state
            .entries
            .get(value)
            .filter(|meta| !meta.evicted)
            .map(|meta| meta.admitted.elapsed() < self.config.entry_lease)
    }

    /// Touches the recency of an entry that was just served.
    fn the_touch(&self, value: &str, refresh: bool) {
        let now = tokio::time::Instant::now();
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        if let Some(meta) = state.entries.get_mut(value).filter(|meta| !meta.evicted) {
            meta.last_access = now;
            if refresh {
                meta.admitted = now;
            }
        }
    }

    /// Pins an entry while an open file may keep its storage allocated.
    fn the_pin(self: &Arc<Self>, value: &str) -> Option<CacheEntryPin> {
        let size = {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            let meta = state.entries.get_mut(value).filter(|meta| !meta.evicted)?;
            meta.active_readers += 1;
            meta.size
        };
        Some(CacheEntryPin {
            core: Arc::clone(self),
            value: value.to_owned(),
            size,
        })
    }

    /// Releases an entry pin and its quota once the last reader closes.
    fn the_unpin(&self, value: &str) {
        let removed = {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            let Some(meta) = state.entries.get_mut(value) else {
                return;
            };
            meta.active_readers = meta.active_readers.saturating_sub(1);
            if meta.active_readers == 0 && meta.evicted {
                let size = meta.size;
                state.entries.remove(value);
                state.total_bytes = state.total_bytes.saturating_sub(size);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = std::fs::remove_file(self.the_entry_path_of(value));
        }
    }

    /// Removes an entry from the cache. Open readers keep its charge until
    /// their file handles close.
    fn the_evict(&self, value: &str) {
        let unlink = {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            let Some(meta) = state.entries.get_mut(value) else {
                return;
            };
            if meta.evicted {
                false
            } else if meta.active_readers > 0 {
                meta.evicted = true;
                true
            } else {
                let size = meta.size;
                state.entries.remove(value);
                state.total_bytes = state.total_bytes.saturating_sub(size);
                true
            }
        };
        if unlink {
            let _ = std::fs::remove_file(self.the_entry_path_of(value));
        }
    }

    /// Reserves quota before an admission creates or writes a temporary.
    fn the_reserve(self: &Arc<Self>, value: &str, size: u64) -> Option<CacheAdmission> {
        let mut victims = VecDeque::new();
        {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            let max_bytes = self.config.max_bytes;
            let max_entries = self.config.max_entries;
            if max_bytes == 0
                || max_entries == 0
                || size > max_bytes
                || state.entries.contains_key(value)
                || state.pending.contains_key(value)
                || state.pending.len() >= max_entries
            {
                return None;
            }

            let available_bytes = max_bytes
                .checked_sub(state.pending_bytes)?
                .checked_sub(size)?;
            let available_entries = max_entries
                .checked_sub(state.pending.len())?
                .checked_sub(1)?;
            let bytes_to_free = state.total_bytes.saturating_sub(available_bytes);
            let entries_to_free = state.entries.len().saturating_sub(available_entries);
            let mut candidates: Vec<(String, EntryMeta)> = state
                .entries
                .iter()
                .filter(|(_, meta)| meta.active_readers == 0 && !meta.evicted)
                .map(|(key, meta)| (key.clone(), *meta))
                .collect();
            candidates.sort_by_key(|(key, meta)| (meta.last_access, key.clone()));
            if candidates.len() < entries_to_free
                || candidates
                    .iter()
                    .map(|(_, meta)| meta.size)
                    .fold(0u64, u64::saturating_add)
                    < bytes_to_free
            {
                return None;
            }

            let mut freed_bytes = 0u64;
            for (key, meta) in candidates {
                if freed_bytes >= bytes_to_free && victims.len() >= entries_to_free {
                    break;
                }
                state.entries.remove(&key);
                state.total_bytes = state.total_bytes.saturating_sub(meta.size);
                freed_bytes = freed_bytes.saturating_add(meta.size);
                victims.push_back(key);
            }
            state.pending.insert(value.to_owned(), size);
            state.pending_bytes += size;
        }
        for victim in victims {
            let _ = std::fs::remove_file(self.the_entry_path_of(&victim));
        }
        Some(CacheAdmission {
            core: Arc::clone(self),
            value: value.to_owned(),
            size,
            active: true,
        })
    }

    /// Finishes an admission after its temporary has been renamed into place.
    fn the_publish(&self, value: &str, size: u64) {
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        let reserved = state.pending.remove(value);
        if reserved != Some(size) {
            return;
        }
        state.pending_bytes = state.pending_bytes.saturating_sub(size);
        let now = tokio::time::Instant::now();
        state.entries.insert(
            value.to_owned(),
            EntryMeta {
                size,
                admitted: now,
                last_access: now,
                active_readers: 0,
                evicted: false,
            },
        );
        state.total_bytes += size;
    }

    /// Releases a reservation that did not become an entry.
    fn the_release_reservation(&self, value: &str, size: u64) {
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        if state.pending.remove(value).is_some() {
            state.pending_bytes = state.pending_bytes.saturating_sub(size);
        }
    }
}

struct CacheAdmission {
    core: Arc<CacheCore>,
    value: String,
    size: u64,
    active: bool,
}

impl CacheAdmission {
    fn the_publish(mut self) {
        self.core.the_publish(&self.value, self.size);
        self.active = false;
    }
}

impl Drop for CacheAdmission {
    fn drop(&mut self) {
        if self.active {
            self.core.the_release_reservation(&self.value, self.size);
        }
    }
}

struct CacheStaging {
    temp_path: PathBuf,
    reservation: Option<CacheAdmission>,
    active: bool,
}

impl CacheStaging {
    fn the_into_parts(mut self) -> (PathBuf, CacheAdmission) {
        self.active = false;
        let reservation = self
            .reservation
            .take()
            .expect("staging owns its cache reservation");
        (self.temp_path.clone(), reservation)
    }
}

impl Drop for CacheStaging {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

struct CacheEntryPin {
    core: Arc<CacheCore>,
    value: String,
    size: u64,
}

impl Drop for CacheEntryPin {
    fn drop(&mut self) {
        self.core.the_unpin(&self.value);
    }
}

/// Where the temporaries of the admissions live.
fn the_tmp_dir(root: &Path) -> PathBuf {
    root.join(TMP_DIR)
}

/// Where the entry of a digest value lives, in the cache's own shards —
/// the same `<ab>/<cd>` spread the store uses, under the cache root.
fn the_entry_path_of(root: &Path, value: &str) -> PathBuf {
    if is_a_digest_name(value) {
        root.join(&value[0..2]).join(&value[2..4]).join(value)
    } else {
        root.join(value)
    }
}

/// Whether a directory name is one of the cache's own shards.
fn is_a_shard_name(name: &str) -> bool {
    name.len() == 2 && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether a file name is the name of a well-formed SHA-256 digest.
fn is_a_digest_name(name: &str) -> bool {
    name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// The hexadecimal of the bytes.
fn the_hex_of(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The name of one temporary: unique enough within the process, and
/// never a digest name.
fn the_temp_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// A read session over the cache's own copy that hashes what it serves,
/// so a local copy that does not verify dies the moment the stream is
/// over. It changes nothing about the bytes: the session is a
/// transport, as the contract says, and the strict reader above keeps
/// its own verdict.
struct SelfHealingSession {
    inner: FileBlobReadSession,
    value: String,
    hasher: Sha256,
    core: Arc<CacheCore>,
    pin: Option<CacheEntryPin>,
    /// Whether the stream reached its natural end: the moment the
    /// verdict is taken.
    finished: bool,
}

#[async_trait::async_trait]
impl BlobReadSession for SelfHealingSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        match self.inner.next_chunk().await {
            Ok(Some(chunk)) => {
                self.hasher.update(&chunk);
                Ok(Some(chunk))
            }
            Ok(None) => {
                if !self.finished {
                    self.finished = true;
                    // The verdict of the whole local copy: a copy that
                    // does not verify is evicted, so the next read
                    // refetches through the verified path.
                    let found = the_hex_of(&std::mem::take(&mut self.hasher).finalize()[..]);
                    if found != self.value {
                        self.core.the_evict(&self.value);
                    }
                }
                Ok(None)
            }
            Err(error) => {
                // A local copy that cannot be served whole is not a
                // copy to keep: the next read is a miss.
                self.core.the_evict(&self.value);
                Err(error)
            }
        }
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        let result = self.inner.close().await;
        self.pin.take();
        result
    }
}

/// A pull-through admission: the bytes of the source pass through once,
/// are hashed while they fly, and are published by rename ONLY if the
/// whole stream verifies. A session that is dropped before the end
/// deletes its own staging: a cancelled admission leaves nothing
/// behind.
struct PullThroughSession {
    inner: Box<dyn BlobReadSession>,
    value: String,
    hasher: Sha256,
    temp_path: PathBuf,
    temp_file: Option<tokio::fs::File>,
    reservation: Option<CacheAdmission>,
    /// Whether the stream reached its natural end and the staging was
    /// decided (published or removed).
    finished: bool,
}

impl PullThroughSession {
    fn the_abandon(&mut self) {
        self.temp_file = None;
        self.reservation = None;
        let _ = std::fs::remove_file(&self.temp_path);
    }

    async fn the_finish(&mut self) {
        if self.finished {
            return;
        }
        if let Some(file) = self.temp_file.as_mut() {
            use tokio::io::AsyncWriteExt;
            if file.flush().await.is_err() {
                self.finished = true;
                self.the_abandon();
                return;
            }
        }
        self.finished = true;
        self.temp_file = None;
        let Some(reservation) = self.reservation.take() else {
            let _ = std::fs::remove_file(&self.temp_path);
            return;
        };
        let found = the_hex_of(&std::mem::take(&mut self.hasher).finalize()[..]);
        let size = std::fs::metadata(&self.temp_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        if found != self.value || size != reservation.size {
            let _ = std::fs::remove_file(&self.temp_path);
            return;
        }
        let entry_path = reservation.core.the_entry_path_of(&self.value);
        if let Some(parent) = entry_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(&self.temp_path, &entry_path).is_err() {
            let _ = std::fs::remove_file(&self.temp_path);
            return;
        }
        reservation.the_publish();
    }
}

impl Drop for PullThroughSession {
    fn drop(&mut self) {
        // Cancelled before the end: the staging dies with the session,
        // and the index was never charged with a half admission.
        self.temp_file = None;
        if !self.finished {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

#[async_trait::async_trait]
impl BlobReadSession for PullThroughSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        match self.inner.next_chunk().await {
            Ok(Some(chunk)) => {
                self.hasher.update(&chunk);
                let write_failed = if let Some(file) = self.temp_file.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    file.write_all(&chunk).await.is_err()
                } else {
                    false
                };
                if write_failed {
                    self.the_abandon();
                }
                Ok(Some(chunk))
            }
            Ok(None) => {
                self.the_finish().await;
                Ok(None)
            }
            Err(error) => {
                self.finished = true;
                self.the_abandon();
                Err(error)
            }
        }
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.finished = true;
        self.the_abandon();
        self.inner.close().await
    }
}

/// The hot cache of verified content, by digest.
///
/// Built once over the content store it decorates; every read route of
/// [`BlobStore`] is served first from the local reserve, and only a
/// miss reaches the source. The decorator keeps every verdict of the
/// source as the law: a miss that the source refuses is refused, a
/// source that is gone is an error, and the cache's own failures are
/// cold.
pub struct HotBlobCache {
    /// The content authority: the only place the truth of a digest
    /// comes from.
    inner: Arc<dyn BlobStore>,
    /// The index, the quota and the singleflight, shared with the
    /// sessions the cache opens.
    core: Arc<CacheCore>,
}

impl HotBlobCache {
    /// Opens the cache over a content authority and a directory.
    ///
    /// The boot scan re-indexes what a previous life of the cache left
    /// on disk (a warm restart pays the source only past the lease),
    /// clamps the reserve back under its quota, and cleans the
    /// temporaries old enough to be nobody's write in progress. A
    /// directory that cannot be created is an `Unavailable`: the cache
    /// is opt-in, and a deployment that asked for it asked for a disk
    /// that must exist.
    pub fn open(inner: Arc<dyn BlobStore>, config: HotCacheConfig) -> Result<Self, BlobError> {
        std::fs::create_dir_all(&config.root)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        std::fs::create_dir_all(the_tmp_dir(&config.root))
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let core = Arc::new(CacheCore {
            config,
            state: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
        });
        core.the_scan_of_boot();
        Ok(Self { inner, core })
    }

    /// How many entries the cache holds and how many bytes they sum
    /// to: the shape of the reserve, for diagnostics and tests.
    pub fn the_entries(&self) -> (usize, u64) {
        self.core.the_entries()
    }

    /// Where the entry of a digest lives. It is the cache's own
    /// convention (the same `<ab>/<cd>` shards as the store), exposed
    /// for diagnostics; it is NOT inside the durable CAS.
    pub fn the_entry_path(&self, digest: &ContentDigest) -> PathBuf {
        self.core.the_entry_path_of(&digest.value)
    }

    /// Whether the cache's own temporaries are clean: no admission in
    /// progress left anything behind.
    pub fn the_cache_is_clean(&self) -> bool {
        self.core.the_cache_is_clean()
    }

    /// Whether this cache may hold the digest at all: it can only
    /// recompute SHA-256, so a digest of another algorithm is served by
    /// the source and admitted never — caching what it cannot check
    /// would be caching a guess.
    fn the_digest_is_admissible(digest: &ContentDigest) -> bool {
        digest.algorithm == DigestAlgorithm::Sha256 && digest.is_well_formed()
    }

    /// The revalidation of a stale entry: one metadata ask to the
    /// source. The source's `false` evicts the entry; its `true`
    /// restarts the lease. This is how the cache learns that the
    /// content was deleted or revoked at the level above it.
    async fn the_revalidate(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        match self.inner.exists(digest).await {
            Ok(false) => {
                self.core.the_evict(&digest.value);
                Ok(false)
            }
            Ok(true) => {
                self.core.the_touch(&digest.value, true);
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// The local verdict of a hit: the copy is read and its digest is
    /// recomputed. `None` says the copy is not servable (rotten,
    /// vanished, unreadable) and was evicted: the caller goes cold.
    async fn the_local_verified(&self, digest: &ContentDigest) -> Option<Vec<u8>> {
        let _pin = self.core.the_pin(&digest.value)?;
        match tokio::fs::read(self.the_entry_path(digest)).await {
            Ok(bytes) if ContentDigest::of_bytes(&bytes) == *digest => {
                self.core.the_touch(&digest.value, false);
                Some(bytes)
            }
            _ => {
                self.core.the_evict(&digest.value);
                None
            }
        }
    }

    /// The miss route: fetch the source ONCE per digest, through the
    /// singleflight, and admit what comes back verified. A failure of
    /// the fetch is the source's own verdict; nothing is admitted.
    async fn the_fetch(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let flight = {
            let mut inflight = self
                .core
                .inflight
                .lock()
                .expect("the singleflight is not poisoned");
            let flight = Arc::clone(inflight.entry(digest.value.clone()).or_insert_with(|| {
                Arc::new(CacheFlightState {
                    cell: OnceCell::new(),
                    waiters: AtomicUsize::new(0),
                })
            }));
            flight.waiters.fetch_add(1, Ordering::Relaxed);
            flight
        };
        let _flight = CacheFlight {
            core: Arc::clone(&self.core),
            value: digest.value.clone(),
            flight: Arc::clone(&flight),
        };
        flight
            .cell
            .get_or_try_init(|| async {
                let bytes = self.inner.get_with(digest, ReadPolicy::Verify).await?;
                self.the_admit(digest, &bytes);
                Ok(bytes)
            })
            .await
            .cloned()
    }

    /// Admits verified bytes into the reserve: staged under `tmp/`,
    /// published by rename, the quota paid before the bytes land. Any
    /// failure of the cache's own disk is swallowed into cold:
    /// admission is a favor, never a duty.
    fn the_admit(&self, digest: &ContentDigest, bytes: &[u8]) {
        if !Self::the_digest_is_admissible(digest) {
            return;
        }
        // The cache's own guarantee: what is on disk under a digest IS
        // that digest. The strict read above already verified; this
        // hash is the admission's own.
        if ContentDigest::of_bytes(bytes) != *digest {
            return;
        }
        let Some(reservation) = self.core.the_reserve(&digest.value, bytes.len() as u64) else {
            return;
        };
        let temp = the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
        if std::fs::write(&temp, bytes).is_err() {
            return;
        }
        let entry_path = self.the_entry_path(digest);
        if let Some(parent) = entry_path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        if std::fs::rename(&temp, &entry_path).is_err() {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        reservation.the_publish();
    }

    /// The serving body of the verified read: the lease decides whether
    /// the hit is served or revalidated, the local copy is always
    /// digest-checked, and everything the local copy cannot answer goes
    /// to the source.
    async fn the_verified_read(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => {
                if let Some(bytes) = self.the_local_verified(digest).await {
                    return Ok(bytes);
                }
            }
            Some(false) => {
                // The lease is over: ask the source whether the content
                // is still there before serving a hit.
                match self.the_revalidate(digest).await {
                    Ok(true) => {
                        if let Some(bytes) = self.the_local_verified(digest).await {
                            return Ok(bytes);
                        }
                    }
                    Ok(false) => return Err(BlobError::NotFound),
                    Err(error) => return Err(error),
                }
            }
            None => {}
        }
        self.the_fetch(digest).await
    }

    /// The local serve of a window, with the store's own range verdicts
    /// over the index's size. `None` says the copy is not servable and
    /// was evicted: the caller goes to the source. `Some(verdict)` is
    /// the answer — the window, or the store's own `LengthMismatch`.
    async fn the_local_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Option<Result<Vec<u8>, BlobError>> {
        let pin = self.core.the_pin(&digest.value)?;
        let size = pin.size;
        let available = size.saturating_sub(offset);
        if offset > size || length > available {
            return Some(Err(BlobError::LengthMismatch {
                expected: length,
                found: available,
            }));
        }
        let mut file = match tokio::fs::File::open(self.the_entry_path(digest)).await {
            Ok(file) => file,
            Err(_) => {
                self.core.the_evict(&digest.value);
                return None;
            }
        };
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; crate::blob::READ_CHUNK_BYTES];
        let mut hashed = 0u64;
        loop {
            use tokio::io::AsyncReadExt;
            match file.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    hasher.update(&buffer[..read]);
                    hashed += read as u64;
                }
                Err(_) => {
                    self.core.the_evict(&digest.value);
                    return None;
                }
            }
        }
        if hashed != size || the_hex_of(&hasher.finalize()[..]) != digest.value {
            self.core.the_evict(&digest.value);
            return None;
        }
        {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                self.core.the_evict(&digest.value);
                return None;
            }
            let Ok(length) = usize::try_from(length) else {
                return Some(Err(BlobError::LengthMismatch {
                    expected: length,
                    found: available,
                }));
            };
            let mut bytes = vec![0u8; length];
            if file.read_exact(&mut bytes).await.is_err() {
                self.core.the_evict(&digest.value);
                return None;
            }
            self.core.the_touch(&digest.value, false);
            Some(Ok(bytes))
        }
    }

    /// The local serve of a hit for the session routes: a native
    /// session over the local file, hashing what it serves so a copy
    /// that does not verify is evicted at the end of its stream.
    async fn the_cached_session(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let pin = self
            .core
            .the_pin(&digest.value)
            .ok_or(BlobError::NotFound)?;
        match FileBlobReadSession::open(digest, self.the_entry_path(digest), request).await {
            Ok(session) => {
                self.core.the_touch(&digest.value, false);
                Ok(Box::new(SelfHealingSession {
                    inner: session,
                    value: digest.value.clone(),
                    hasher: Sha256::new(),
                    core: Arc::clone(&self.core),
                    pin: Some(pin),
                    finished: false,
                }))
            }
            Err(error) => {
                self.core.the_evict(&digest.value);
                Err(error)
            }
        }
    }
}

/// The behavior of the decorated store. The write route, the reclaiming
/// views and the sidecars belong to the source: the cache adds no
/// writes and no deletion — the durable CAS keeps its collector, its
/// conditional deletes and its ledger, and the collector never sees
/// the cache.
#[async_trait::async_trait]
impl BlobStore for HotBlobCache {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    /// Reads the content of a digest: the hit is local, the miss is
    /// the source's verified read.
    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await
    }

    /// Whether the content is there. A fresh entry answers from the
    /// local metadata; past the lease the source is asked, and its
    /// `false` evicts. The cache never claims a presence the source
    /// would deny once the lease gives it a chance to answer.
    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => Ok(true),
            Some(false) => self.the_revalidate(digest).await,
            None => self.inner.exists(digest).await,
        }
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

    async fn resume(
        &self,
        handle: &str,
        written: u64,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.resume(handle, written).await
    }

    /// Reads the content under an explicit policy.
    ///
    /// `Verify` is the cache's own route: hits are served from the
    /// local reserve after the lease and the local verdict, misses are
    /// the source's verified read, and what passed is admitted.
    /// `Trust` checks nothing, so it caches nothing: it is a
    /// pass-through, and it never admits.
    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        match policy {
            ReadPolicy::Trust => self.inner.get_with(digest, policy).await,
            ReadPolicy::Verify => self.the_verified_read(digest).await,
        }
    }

    /// The length of the content: local metadata for a fresh entry,
    /// the source's metadata past the lease or on a miss.
    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => match self.core.the_entry_size(&digest.value) {
                Some(size) => {
                    self.core.the_touch(&digest.value, false);
                    Ok(size)
                }
                None => self.inner.length(digest).await,
            },
            Some(false) => match self.the_revalidate(digest).await {
                Ok(true) => match self.core.the_entry_size(&digest.value) {
                    Some(size) => Ok(size),
                    None => self.inner.length(digest).await,
                },
                Ok(false) => self.inner.length(digest).await,
                Err(error) => Err(error),
            },
            None => self.inner.length(digest).await,
        }
    }

    /// Returns the age reported by the durable content authority.
    async fn age(&self, digest: &ContentDigest) -> Result<Option<Duration>, BlobError> {
        self.inner.age(digest).await
    }

    /// Reads a range: a fresh entry serves the window from the local
    /// file with the store's own range verdicts after verifying the
    /// complete cached object against its digest. A corrupt or incomplete
    /// local copy is discarded and the request retries through the source.
    /// Past the lease or on a miss it is the source's range, and a
    /// range never admits anything.
    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => match self.the_local_range(digest, offset, length).await {
                Some(served) => served,
                // The copy is gone or short: cold.
                None => self.inner.read_range(digest, offset, length).await,
            },
            Some(false) => match self.the_revalidate(digest).await {
                Ok(true) => match self.the_local_range(digest, offset, length).await {
                    Some(served) => served,
                    None => self.inner.read_range(digest, offset, length).await,
                },
                Ok(false) => self.inner.read_range(digest, offset, length).await,
                Err(error) => Err(error),
            },
            None => self.inner.read_range(digest, offset, length).await,
        }
    }

    /// Opens a native read session (HSP-401).
    ///
    /// A hit is served by a session over the local file — one that
    /// hashes what it serves and evicts a copy that does not verify. A
    /// miss of the WHOLE content is a pull-through: the source streams
    /// once, the stream is hashed while it flies, and only a stream
    /// that verifies is published. A range miss is a pass-through: a
    /// range is never admitted.
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => {}
            Some(false) => {
                match self.the_revalidate(digest).await {
                    Ok(true) => {}
                    // The content is not there any more: the same
                    // verdict a fresh miss would get, without opening
                    // a body.
                    Ok(false) => return Err(BlobError::NotFound),
                    Err(error) => return Err(error),
                }
            }
            None => {}
        }
        if self.core.the_entry_is_fresh(&digest.value).is_some() {
            match self.the_cached_session(digest, request).await {
                Ok(session) => return Ok(session),
                Err(_) => {
                    // The copy vanished between the index and the
                    // open: fall through, exactly as a miss would.
                }
            }
        }
        let inner = self.inner.open_read(digest, request).await?;
        let whole = request.range.is_none();
        if whole && Self::the_digest_is_admissible(digest) {
            let size = inner.the_info().total_length;
            let Some(reservation) = self.core.the_reserve(&digest.value, size) else {
                return Ok(inner);
            };
            let temp_path =
                the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
            let staging = CacheStaging {
                temp_path,
                reservation: Some(reservation),
                active: true,
            };
            match std::fs::File::create(&staging.temp_path).map(tokio::fs::File::from_std) {
                Ok(file) => {
                    let (temp_path, reservation) = staging.the_into_parts();
                    Ok(Box::new(PullThroughSession {
                        inner,
                        value: digest.value.clone(),
                        hasher: Sha256::new(),
                        temp_path,
                        temp_file: Some(file),
                        reservation: Some(reservation),
                        finished: false,
                    }))
                }
                Err(_) => Ok(inner),
            }
        } else {
            Ok(inner)
        }
    }

    /// Checks that the content is still the one its digest says.
    ///
    /// An entry whose local copy verifies is `Ok`; a copy that does not
    /// verify is evicted and the DURABLE verdict is reported — the
    /// scrub must learn the truth of the authority, not of the cache.
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        match self.core.the_entry_is_fresh(&digest.value) {
            Some(true) => {}
            Some(false) => match self.the_revalidate(digest).await {
                Ok(true) => {}
                Ok(false) => return Err(BlobError::NotFound),
                Err(error) => return Err(error),
            },
            None => return self.inner.verify(digest).await,
        }
        let Some(_pin) = self.core.the_pin(&digest.value) else {
            return self.inner.verify(digest).await;
        };
        match tokio::fs::read(self.the_entry_path(digest)).await {
            Ok(bytes) if ContentDigest::of_bytes(&bytes) == *digest => {
                self.core.the_touch(&digest.value, false);
                Ok(())
            }
            _ => {
                self.core.the_evict(&digest.value);
                self.inner.verify(digest).await
            }
        }
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn opens_read_sessions(&self) -> bool {
        self.inner.opens_read_sessions()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }

    fn the_write_hash_ledger(&self) -> Option<&WriteHashLedger> {
        self.inner.the_write_hash_ledger()
    }

    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.inner.put_sidecar(name, bytes).await
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        self.inner.get_sidecar(name).await
    }

    /// The bounded sidecar read belongs to the source: the cache adds no
    /// evidence and no second bound, it passes the ask through, so the
    /// store that holds the bytes limits them the way it knows.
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
