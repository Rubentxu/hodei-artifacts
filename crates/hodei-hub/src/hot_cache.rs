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
//! - The strict reader verifies every byte it serves, or preserves the
//!   underlying store's verified content and its original reservation.
//!   A cold strict read therefore never reopens a located source to prove
//!   it twice. Admission copies that verified content in bounded chunks
//!   under separate cache quota; cache failure still degrades to cold.
//! - Manifest windows use one pinned range, including on cache hits, and
//!   authenticate complete blocks themselves without hashing the whole
//!   entry first. Corruption after pinning is an explicit block error,
//!   never a silent switch of source or admission of a fragment; the
//!   verdict is reported to the pinned session, which evicts the entry
//!   so the NEXT request repopulates it from the source.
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
//!   and published by rename: no partial entry is ever visible. Surviving
//!   temporaries are counted on startup and prevent new admissions until
//!   they are safely removed and the cache is reopened.
//!
//! # Failure behavior
//!
//! Every failure OF THE CACHE (a full disk, a vanished file, a rename
//! that cannot happen) degrades to **cold**: the read falls through to
//! the source, and the caller sees what it would have seen without the
//! cache. A cache failure is never surfaced as a read error while the
//! source can still answer, and never serves by itself what the source
//! says is not there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use sha2::{Digest as DigestTrait, Sha256};
use tokio::sync::OnceCell;

use crate::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, ReadPolicy, ReadRequest,
    ReadSessionInfo, WriteHashLedger,
};
use crate::reclaim::{BlobReclaim, ConditionalBlob};
use crate::verified_read::{
    TheReservation, VerifiedContent, VerifiedContentSource, VerifiedReadError, VerifiedRoute,
};

/// The directory, inside the cache root, where admissions in progress
/// live. It is the cache's own staging: nothing here is ever an entry.
const TMP_DIR: &str = "tmp";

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
    /// Existing temporaries without a reservation in this process.
    orphaned_bytes: u64,
    orphaned_entries: usize,
    staging_blocked: bool,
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
    _root_lock: Option<std::fs::File>,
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
    /// life of the cache left on disk becomes entries again, and surviving
    /// temporaries count against the quota without assuming they are abandoned.
    fn the_scan_of_boot(&self) {
        let now = tokio::time::Instant::now();
        let root = &self.config.root;
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        match std::fs::read_dir(the_tmp_dir(root)) {
            Ok(temps) => {
                for temp in temps {
                    let Ok(temp) = temp else {
                        state.staging_blocked = true;
                        state.orphaned_bytes = u64::MAX;
                        state.orphaned_entries = usize::MAX;
                        break;
                    };
                    let metadata = temp.metadata();
                    state.staging_blocked = true;
                    state.orphaned_bytes = state.orphaned_bytes.saturating_add(
                        metadata
                            .ok()
                            .filter(|meta| meta.is_file())
                            .map_or(u64::MAX, |meta| meta.len()),
                    );
                    state.orphaned_entries = state.orphaned_entries.saturating_add(1);
                }
            }
            Err(_) => {
                state.staging_blocked = true;
                state.orphaned_bytes = u64::MAX;
                state.orphaned_entries = usize::MAX;
            }
        }
        drop(state);
        if self.the_scan_entries(now).is_err() {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            state.staging_blocked = true;
            return;
        }
        // The reserve of a previous life may be over the quota this
        // life declares: the same eviction as always, oldest first.
        loop {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            if state.total_bytes.saturating_add(state.orphaned_bytes) <= self.config.max_bytes
                && state.entries.len().saturating_add(state.orphaned_entries)
                    <= self.config.max_entries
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
            if let Err(error) = std::fs::remove_file(self.the_entry_path_of(&victim_key))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                state.staging_blocked = true;
                break;
            }
            if let Some(meta) = state.entries.remove(&victim_key) {
                state.total_bytes = state.total_bytes.saturating_sub(meta.size);
            }
        }
    }

    fn the_scan_entries(&self, now: tokio::time::Instant) -> std::io::Result<()> {
        let root = &self.config.root;
        let mut entries = HashMap::new();
        let mut total_bytes = 0u64;
        for shard in std::fs::read_dir(root)? {
            let shard = shard?;
            let name = shard.file_name();
            if name == TMP_DIR || name == ".cache.lock" {
                continue;
            }
            if !is_a_shard_name(&name.to_string_lossy()) {
                return Err(std::io::Error::other("unexpected cache root entry"));
            }
            if !shard.file_type()?.is_dir() {
                return Err(std::io::Error::other("invalid cache shard"));
            }
            for shard_two in std::fs::read_dir(shard.path())? {
                let shard_two = shard_two?;
                if !is_a_shard_name(&shard_two.file_name().to_string_lossy()) {
                    return Err(std::io::Error::other("unexpected cache shard entry"));
                }
                if !shard_two.file_type()?.is_dir() {
                    return Err(std::io::Error::other("invalid cache shard"));
                }
                for file in std::fs::read_dir(shard_two.path())? {
                    let file = file?;
                    let name = file.file_name().to_string_lossy().to_string();
                    if !is_a_digest_name(&name)
                        || file.path() != self.the_entry_path_of(&name)
                        || !file.file_type()?.is_file()
                    {
                        return Err(std::io::Error::other("invalid cached entry"));
                    }
                    let size = file.metadata()?.len();
                    total_bytes = total_bytes
                        .checked_add(size)
                        .ok_or_else(|| std::io::Error::other("cache size overflow"))?;
                    if entries
                        .insert(
                            name,
                            EntryMeta {
                                size,
                                admitted: now,
                                last_access: now,
                                active_readers: 0,
                                evicted: false,
                            },
                        )
                        .is_some()
                    {
                        return Err(std::io::Error::other("duplicate cached entry"));
                    }
                }
            }
        }
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        state.entries = entries;
        state.total_bytes = total_bytes;
        Ok(())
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
            .unwrap_or(false)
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
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        let Some(meta) = state.entries.get_mut(value) else {
            return;
        };
        meta.active_readers = meta.active_readers.saturating_sub(1);
        if meta.active_readers == 0 && meta.evicted && self.the_remove_entry(value) {
            let meta = state.entries.remove(value).expect("entry is indexed");
            state.total_bytes = state.total_bytes.saturating_sub(meta.size);
        }
    }

    /// Removes an entry from the cache. Open readers keep its charge until
    /// their file handles close.
    fn the_evict(&self, value: &str) {
        let mut state = self.state.lock().expect("the cache index is not poisoned");
        let Some(meta) = state.entries.get_mut(value) else {
            return;
        };
        meta.evicted = true;
        if self.the_remove_entry(value) && meta.active_readers == 0 {
            let meta = state.entries.remove(value).expect("entry is indexed");
            state.total_bytes = state.total_bytes.saturating_sub(meta.size);
        }
    }

    fn the_remove_entry(&self, value: &str) -> bool {
        match std::fs::remove_file(self.the_entry_path_of(value)) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }

    /// Reserves quota before an admission creates or writes a temporary.
    fn the_reserve(self: &Arc<Self>, value: &str, size: u64) -> Option<CacheAdmission> {
        self.the_reserve_with(value, size, |key| self.the_remove_entry(key))
    }

    fn the_reserve_with<F>(
        self: &Arc<Self>,
        value: &str,
        size: u64,
        mut remove: F,
    ) -> Option<CacheAdmission>
    where
        F: FnMut(&str) -> bool,
    {
        {
            let mut state = self.state.lock().expect("the cache index is not poisoned");
            let max_bytes = self.config.max_bytes;
            let max_entries = self.config.max_entries;
            if state.staging_blocked
                || max_bytes == 0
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
                .filter(|(_, meta)| meta.active_readers == 0)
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

            for (key, meta) in candidates {
                if state.total_bytes <= available_bytes && state.entries.len() <= available_entries
                {
                    break;
                }
                if !remove(&key) {
                    continue;
                }
                state.entries.remove(&key);
                state.total_bytes = state.total_bytes.saturating_sub(meta.size);
            }
            if state.total_bytes > available_bytes || state.entries.len() > available_entries {
                return None;
            }
            state.pending.insert(value.to_owned(), size);
            state.pending_bytes += size;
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

    /// Removes a completed flight from the singleflight map if the slot
    /// still points to this flight instance.
    fn the_finish_flight(&self, value: &str, flight: &Arc<CacheFlightState>) {
        let mut inflight = self
            .inflight
            .lock()
            .expect("the singleflight is not poisoned");
        if inflight
            .get(value)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            inflight.remove(value);
        }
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
    file: Option<std::fs::File>,
    reservation: Option<CacheAdmission>,
    written: u64,
    #[cfg(test)]
    before_write: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for CacheStaging {
    fn drop(&mut self) {
        self.file.take();
        if let Err(error) = std::fs::remove_file(&self.temp_path)
            && error.kind() != std::io::ErrorKind::NotFound
            && let Some(reservation) = self.reservation.as_mut()
        {
            // Keep the charge if the temporary could not be removed.
            reservation.active = false;
        }
    }
}

async fn the_write_staging<F>(mut staging: CacheStaging, write: F) -> Option<CacheStaging>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(before_write) = staging.before_write.take() {
            before_write();
        }
        let file = staging.file.as_mut()?;
        write(file).ok()?;
        Some(staging)
    })
    .await
    .ok()
    .flatten()
}

struct CacheEntryPin {
    core: Arc<CacheCore>,
    value: String,
    size: u64,
}

async fn the_read_with_pin<F>(
    pin: CacheEntryPin,
    read: F,
) -> Result<(CacheEntryPin, std::io::Result<Vec<u8>>), tokio::task::JoinError>
where
    F: FnOnce() -> std::io::Result<Vec<u8>> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let result = read();
        (pin, result)
    })
    .await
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
struct CachedFile {
    file: std::fs::File,
    _pin: CacheEntryPin,
    #[cfg(test)]
    before_read: Option<Box<dyn FnOnce() + Send>>,
}

struct CachedFileSession {
    info: ReadSessionInfo,
    file: Option<CachedFile>,
    read: u64,
    open: bool,
}

impl CachedFileSession {
    async fn open(
        digest: ContentDigest,
        path: PathBuf,
        request: ReadRequest,
        pin: CacheEntryPin,
    ) -> Result<Self, BlobError> {
        Self::open_with(digest, path, request, pin, || {}).await
    }

    async fn open_with<F>(
        digest: ContentDigest,
        path: PathBuf,
        request: ReadRequest,
        pin: CacheEntryPin,
        opened: F,
    ) -> Result<Self, BlobError>
    where
        F: FnOnce() + Send + 'static,
    {
        Self::open_mode(digest, path, request, pin, opened, true).await
    }

    async fn open_mode<F>(
        digest: ContentDigest,
        path: PathBuf,
        request: ReadRequest,
        pin: CacheEntryPin,
        opened: F,
        verify_whole: bool,
    ) -> Result<Self, BlobError>
    where
        F: FnOnce() + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let mut file = std::fs::File::open(path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    BlobError::NotFound
                } else {
                    BlobError::Unavailable(error.to_string())
                }
            })?;
            opened();
            let size = file
                .metadata()
                .map_err(|error| BlobError::Unavailable(error.to_string()))?
                .len();
            if size != pin.size {
                return Err(BlobError::Unavailable("cached length changed".into()));
            }
            if let Some(expected) = request.expected_length
                && expected != size
            {
                return Err(BlobError::LengthMismatch {
                    expected,
                    found: size,
                });
            }
            let (offset, length) = match request.range {
                Some(range) => {
                    let available = size.saturating_sub(range.offset);
                    if range.offset > size || range.length > available {
                        return Err(BlobError::LengthMismatch {
                            expected: range.length,
                            found: available,
                        });
                    }
                    (range.offset, range.length)
                }
                None => (0, size),
            };
            if verify_whole {
                let mut hasher = Sha256::new();
                let mut buffer = vec![0u8; crate::blob::READ_CHUNK_BYTES];
                let mut hashed = 0u64;
                loop {
                    let count = file
                        .read(&mut buffer)
                        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
                    if count == 0 {
                        break;
                    }
                    hasher.update(&buffer[..count]);
                    hashed = hashed.saturating_add(count as u64);
                }
                let found = the_hex_of(&hasher.finalize()[..]);
                if hashed != size || found != digest.value {
                    let core = Arc::clone(&pin.core);
                    let value = pin.value.clone();
                    drop(file);
                    drop(pin);
                    core.the_evict(&value);
                    return Err(BlobError::Corrupted {
                        expected: digest,
                        found: ContentDigest::sha256(found),
                    });
                }
            }
            file.seek(std::io::SeekFrom::Start(offset))
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            Ok(Self {
                info: ReadSessionInfo {
                    digest,
                    total_length: size,
                    offset,
                    length,
                },
                file: Some(CachedFile {
                    file,
                    _pin: pin,
                    #[cfg(test)]
                    before_read: None,
                }),
                read: 0,
                open: true,
            })
        })
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?
    }
}

#[async_trait::async_trait]
impl BlobReadSession for CachedFileSession {
    fn read_origin(&self) -> crate::blob::ReadOrigin {
        crate::blob::ReadOrigin::HotCache
    }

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
        let Some(mut file) = self.file.take() else {
            self.open = false;
            return Err(BlobError::SessionClosed);
        };
        let wanted =
            (self.info.length - self.read).min(crate::blob::READ_CHUNK_BYTES as u64) as usize;
        let result = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            #[cfg(test)]
            if let Some(before_read) = file.before_read.take() {
                before_read();
            }
            let mut buffer = vec![0; wanted];
            let result = file.file.read_exact(&mut buffer);
            (file, buffer, result)
        })
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let (file, buffer, result) = result;
        if let Err(error) = result {
            self.open = false;
            return Err(if error.kind() == std::io::ErrorKind::UnexpectedEof {
                BlobError::LengthMismatch {
                    expected: self.info.length,
                    found: self.read,
                }
            } else {
                BlobError::Unavailable(error.to_string())
            });
        }
        self.read += buffer.len() as u64;
        self.file = Some(file);
        Ok(Some(Bytes::from(buffer)))
    }

    fn bytes_read(&self) -> u64 {
        self.read
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.open = false;
        self.file.take();
        Ok(())
    }
}

struct SelfHealingSession {
    inner: CachedFileSession,
    value: String,
    hasher: Sha256,
    core: Arc<CacheCore>,
    /// Whether the stream reached its natural end: the moment the
    /// verdict is taken.
    finished: bool,
}

#[async_trait::async_trait]
impl BlobReadSession for SelfHealingSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    fn read_origin(&self) -> crate::blob::ReadOrigin {
        crate::blob::ReadOrigin::HotCache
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
                    if self.inner.info.offset == 0
                        && self.inner.info.length == self.inner.info.total_length
                        && found != self.value
                    {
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

    fn report_corruption(&mut self) {
        self.core.the_evict(&self.value);
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.inner.close().await
    }
}

/// A manifest hit pinned over the cache's own copy.
///
/// The manifest reader authenticates complete blocks itself and is
/// the only layer that learns a block is corrupt; this wrapper is
/// how that verdict reaches the copy's owner. Reporting evicts the
/// entry for future reads while the pinned session keeps serving
/// the read in progress until it closes: no source switch, and the
/// rejected block is never handed out by the reader above. A local
/// read failure evicts as well, like the self-healing session: a
/// copy that cannot be served whole is not a copy to keep.
struct PinnedCacheSession {
    inner: CachedFileSession,
    value: String,
    core: Arc<CacheCore>,
}

#[async_trait::async_trait]
impl BlobReadSession for PinnedCacheSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    fn read_origin(&self) -> crate::blob::ReadOrigin {
        self.inner.read_origin()
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        match self.inner.next_chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(error) => {
                self.core.the_evict(&self.value);
                Err(error)
            }
        }
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    fn report_corruption(&mut self) {
        self.core.the_evict(&self.value);
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.inner.close().await
    }
}

struct CacheMissSession(Box<dyn BlobReadSession>);

#[async_trait::async_trait]
impl BlobReadSession for CacheMissSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.0.the_info()
    }
    fn read_origin(&self) -> crate::blob::ReadOrigin {
        crate::blob::ReadOrigin::Underlying
    }
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        self.0.next_chunk().await
    }
    fn bytes_read(&self) -> u64 {
        self.0.bytes_read()
    }
    fn report_corruption(&mut self) {
        self.0.report_corruption();
    }
    async fn close(&mut self) -> Result<(), BlobError> {
        self.0.close().await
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
    staging: Option<CacheStaging>,
    /// Whether the stream reached its natural end and the staging was
    /// decided (published or removed).
    finished: bool,
}

impl PullThroughSession {
    fn the_abandon(&mut self) {
        self.staging.take();
    }

    fn the_finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let Some(mut staging) = self.staging.take() else {
            return;
        };
        staging.file.take();
        let Some(reservation) = staging.reservation.as_ref() else {
            return;
        };
        let found = the_hex_of(&std::mem::take(&mut self.hasher).finalize()[..]);
        let size = std::fs::metadata(&staging.temp_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        if found != self.value || size != reservation.size {
            return;
        }
        let entry_path = reservation.core.the_entry_path_of(&self.value);
        if let Some(parent) = entry_path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if std::fs::rename(&staging.temp_path, &entry_path).is_err() {
            return;
        }
        if let Some(reservation) = staging.reservation.take() {
            reservation.the_publish();
        }
    }
}

#[async_trait::async_trait]
impl BlobReadSession for PullThroughSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    fn read_origin(&self) -> crate::blob::ReadOrigin {
        self.inner.read_origin()
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        match self.inner.next_chunk().await {
            Ok(Some(chunk)) => {
                self.hasher.update(&chunk);
                if let Some(mut staging) = self.staging.take() {
                    let next = staging.written.checked_add(chunk.len() as u64);
                    if next.is_some_and(|size| {
                        staging.reservation.as_ref().is_some_and(|r| size <= r.size)
                    }) {
                        staging.written = next.expect("checked staging length");
                        let bytes = chunk.clone();
                        self.staging = the_write_staging(staging, move |file| {
                            use std::io::Write;
                            file.write_all(&bytes)
                        })
                        .await;
                    }
                }
                Ok(Some(chunk))
            }
            Ok(None) => {
                self.the_finish();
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

    fn report_corruption(&mut self) {
        self.inner.report_corruption();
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
    /// on disk (a warm restart pays the source only past the lease) and
    /// counts surviving temporaries. New admissions remain disabled until
    /// the temporaries are safely removed and the cache is reopened. A
    /// directory that cannot be created or exclusively locked is an
    /// `Unavailable`. The lock is advisory and requires all users of the
    /// directory to cooperate; its lock file must not be removed or replaced
    /// while the cache or its sessions are alive.
    pub fn open(inner: Arc<dyn BlobStore>, config: HotCacheConfig) -> Result<Self, BlobError> {
        std::fs::create_dir_all(&config.root)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let root_lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(config.root.join(".cache.lock"))
            .map_err(|error| BlobError::Unavailable(format!("cache lock: {error}")))?;
        root_lock
            .try_lock()
            .map_err(|error| BlobError::Unavailable(format!("cache lock: {error}")))?;
        std::fs::create_dir_all(the_tmp_dir(&config.root))
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let core = Arc::new(CacheCore {
            config,
            state: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
            _root_lock: Some(root_lock),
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

    /// Whether the digest is admissible and present in the local index,
    /// along with whether its revalidation lease is still fresh.
    fn the_entry_freshness(&self, digest: &ContentDigest) -> Option<bool> {
        if !Self::the_digest_is_admissible(digest) {
            return None;
        }
        self.core.the_entry_is_fresh(&digest.value)
    }

    /// The revalidation of a stale entry: one metadata ask to the
    /// source. The source's `false` evicts the entry; its `true`
    /// restarts the lease. This is how the cache learns that the
    /// content was deleted or revoked at the level above it.
    async fn the_revalidate(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        if !Self::the_digest_is_admissible(digest) {
            return self.inner.exists(digest).await;
        }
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
        if !Self::the_digest_is_admissible(digest) {
            return None;
        }
        let pin = self.core.the_pin(&digest.value)?;
        let path = self.the_entry_path(digest);
        let (_pin, result) = the_read_with_pin(pin, move || std::fs::read(path))
            .await
            .ok()?;
        match result {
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
        if !Self::the_digest_is_admissible(digest) {
            return self.inner.get_with(digest, ReadPolicy::Verify).await;
        }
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
        let result = flight
            .cell
            .get_or_try_init(|| async {
                let outcome = match self.inner.get_with(digest, ReadPolicy::Verify).await {
                    Ok(bytes) => {
                        self.the_admit(digest, &bytes);
                        Ok(bytes)
                    }
                    Err(error) => Err(error),
                };
                self.core.the_finish_flight(&digest.value, &flight);
                outcome
            })
            .await
            .cloned();
        self.core.the_finish_flight(&digest.value, &flight);
        result
    }

    /// Admits verified bytes into the reserve: staged under `tmp/`,
    /// published by rename, the quota paid before the bytes land. Any
    /// failure of the cache's own disk is swallowed into cold:
    /// admission is a favor, never a duty.
    fn the_admit(&self, digest: &ContentDigest, bytes: &[u8]) {
        self.the_admit_with(digest, bytes, |file, _| {
            use std::io::Write;
            file.write_all(bytes)
        });
    }

    fn the_admit_with<F>(&self, digest: &ContentDigest, bytes: &[u8], write: F)
    where
        F: FnOnce(&mut std::fs::File, &Path) -> std::io::Result<()>,
    {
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
        let temp_path = the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
        let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        else {
            return;
        };
        let mut staging = CacheStaging {
            temp_path,
            file: Some(file),
            reservation: Some(reservation),
            written: 0,
            #[cfg(test)]
            before_write: None,
        };
        if write(
            staging.file.as_mut().expect("staging file"),
            &staging.temp_path,
        )
        .is_err()
        {
            return;
        }
        staging.file.take();
        let entry_path = self.the_entry_path(digest);
        if let Some(parent) = entry_path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if std::fs::rename(&staging.temp_path, &entry_path).is_err() {
            return;
        }
        if let Some(reservation) = staging.reservation.take() {
            reservation.the_publish();
        }
    }

    /// The serving body of the verified read: the lease decides whether
    /// the hit is served or revalidated, the local copy is always
    /// digest-checked, and everything the local copy cannot answer goes
    /// to the source.
    async fn the_verified_read(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        if !Self::the_digest_is_admissible(digest) {
            return self.inner.get_with(digest, ReadPolicy::Verify).await;
        }
        match self.the_entry_freshness(digest) {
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
        if !Self::the_digest_is_admissible(digest) {
            return None;
        }
        let pin = self.core.the_pin(&digest.value)?;
        let size = pin.size;
        let available = size.saturating_sub(offset);
        if offset > size || length > available {
            return Some(Err(BlobError::LengthMismatch {
                expected: length,
                found: available,
            }));
        }
        let path = self.the_entry_path(digest);
        let expected = digest.value.clone();
        let Ok(length) = usize::try_from(length) else {
            return Some(Err(BlobError::LengthMismatch {
                expected: length,
                found: available,
            }));
        };
        let result = the_read_with_pin(pin, move || {
            use std::io::{Read, Seek};
            let mut file = std::fs::File::open(path)?;
            let mut hasher = Sha256::new();
            let mut buffer = vec![0u8; crate::blob::READ_CHUNK_BYTES];
            let mut hashed = 0u64;
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                hashed += read as u64;
            }
            if hashed != size || the_hex_of(&hasher.finalize()[..]) != expected {
                return Err(std::io::Error::other(
                    "cached content does not match digest",
                ));
            }
            file.seek(std::io::SeekFrom::Start(offset))?;
            let mut bytes = vec![0u8; length];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        })
        .await
        .ok()?;
        let (_pin, result) = result;
        match result {
            Ok(bytes) => {
                self.core.the_touch(&digest.value, false);
                Some(Ok(bytes))
            }
            Err(_) => {
                self.core.the_evict(&digest.value);
                None
            }
        }
    }

    /// Admits from the original verified content, never by reopening its source.
    /// A bounded copy pays only cache quota; the data-plane lease stays intact.
    async fn the_admit_content(&self, digest: &ContentDigest, content: &Arc<VerifiedContent>) {
        if !Self::the_digest_is_admissible(digest) {
            return;
        }
        let size = content.the_length();
        let Some(reservation) = self.core.the_reserve(&digest.value, size) else {
            return;
        };
        let temp_path = the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
        let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        else {
            return;
        };
        let mut staging = CacheStaging {
            temp_path,
            file: Some(file),
            reservation: Some(reservation),
            written: 0,
            #[cfg(test)]
            before_write: None,
        };
        let mut offset = 0;
        let mut hasher = Sha256::new();
        while offset < size {
            let length = (size - offset).min(crate::blob::READ_CHUNK_BYTES as u64);
            // The owner-preserving interval: the Bytes written below
            // carries its own reservation into the blocking write, so
            // the promoted copy stays covered until the write lands --
            // the `Vec` of `the_interval` dropped that permit while
            // its bytes were still being written.
            let Ok(bytes) = content.the_interval_bytes(offset, length).await else {
                return;
            };
            hasher.update(&bytes);
            let held = Arc::clone(content);
            let Some(next) = the_write_staging(staging, move |file| {
                let _held = held;
                use std::io::Write;
                file.write_all(&bytes)
            })
            .await
            else {
                return;
            };
            staging = next;
            offset += length;
        }
        if the_hex_of(&hasher.finalize()[..]) != digest.value {
            return;
        }
        staging.file.take();
        let path = self.the_entry_path(digest);
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if std::fs::rename(&staging.temp_path, path).is_err() {
            return;
        }
        if let Some(reservation) = staging.reservation.take() {
            reservation.the_publish();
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
        if !Self::the_digest_is_admissible(digest) {
            return Err(BlobError::NotFound);
        }
        let pin = self
            .core
            .the_pin(&digest.value)
            .ok_or(BlobError::NotFound)?;
        match CachedFileSession::open(digest.clone(), self.the_entry_path(digest), request, pin)
            .await
        {
            Ok(session) => {
                self.core.the_touch(&digest.value, false);
                Ok(Box::new(SelfHealingSession {
                    inner: session,
                    value: digest.value.clone(),
                    hasher: Sha256::new(),
                    core: Arc::clone(&self.core),
                    finished: false,
                }))
            }
            Err(error) => {
                if !matches!(error, BlobError::LengthMismatch { .. }) {
                    self.core.the_evict(&digest.value);
                }
                Err(error)
            }
        }
    }
}

#[async_trait::async_trait]
impl VerifiedContentSource for HotBlobCache {
    fn the_read_ceiling(&self) -> Option<u64> {
        self.inner
            .the_verified_source()
            .and_then(VerifiedContentSource::the_read_ceiling)
    }

    async fn the_verified_content(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
        route: &VerifiedRoute,
    ) -> Result<VerifiedContent, VerifiedReadError> {
        if self.the_entry_freshness(digest) == Some(false) && !self.the_revalidate(digest).await? {
            return Err(BlobError::NotFound.into());
        }
        if Self::the_digest_is_admissible(digest)
            && let Some(size) = self.core.the_entry_size(&digest.value)
        {
            let declared = expected_length.unwrap_or(size);
            let ceiling = match (route.ceiling, self.the_read_ceiling()) {
                (Some(caller), Some(source)) => Some(caller.min(source)),
                (caller, source) => caller.or(source),
            };
            if ceiling.is_some_and(|max| declared > max) {
                return Err(VerifiedReadError::SpoolExceeds);
            }
            let reservation = if declared <= route.small_limit {
                TheReservation::of_the_buffer(declared, route).await?
            } else {
                TheReservation::of_the_spool(declared, route).await?
            };
            match self
                .the_cached_session(
                    digest,
                    ReadRequest {
                        range: None,
                        expected_length,
                    },
                )
                .await
            {
                Ok(session) => {
                    return if declared <= route.small_limit {
                        crate::verified_read::the_buffered_content(
                            session,
                            digest,
                            declared,
                            route,
                            reservation,
                        )
                        .await
                    } else {
                        crate::verified_read::the_spooled_content(
                            session,
                            digest,
                            declared,
                            route,
                            reservation,
                        )
                        .await
                    };
                }
                Err(error @ BlobError::LengthMismatch { .. }) => return Err(error.into()),
                Err(_) => {}
            }
        }
        let source = self.inner.the_verified_source().ok_or_else(|| {
            BlobError::Unavailable("the source lost its verified-content capability".into())
        })?;
        let content = Arc::new(
            source
                .the_verified_content(digest, expected_length, route)
                .await?,
        );
        self.the_admit_content(digest, &content).await;
        Arc::try_unwrap(content).map_err(|_| {
            BlobError::Unavailable(
                "cache admission retained verified content after completion".into(),
            )
            .into()
        })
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
        match self.the_entry_freshness(digest) {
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
        match self.the_entry_freshness(digest) {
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
        match self.the_entry_freshness(digest) {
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

    /// Opens a native read session.
    ///
    /// A hit verifies the complete cached object against its digest before
    /// serving bytes and wraps the local file in a self-healing session as
    /// defense-in-depth. A miss of the whole content is a pull-through: the
    /// source streams once, the stream is hashed while it flies, and only a
    /// stream that verifies is published. A range miss is a pass-through: a
    /// range is never admitted.
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        match self.the_entry_freshness(digest) {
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
        if self.the_entry_freshness(digest).is_some() {
            match self.the_cached_session(digest, request).await {
                Ok(session) => return Ok(session),
                Err(error @ BlobError::LengthMismatch { .. }) => return Err(error),
                Err(_) => {
                    // The copy vanished or failed verification between the
                    // index and the open: fall through, as a miss would.
                }
            }
        }
        let inner: Box<dyn BlobReadSession> = Box::new(CacheMissSession(
            self.inner.open_read(digest, request).await?,
        ));
        let whole = request.range.is_none();
        if whole && Self::the_digest_is_admissible(digest) {
            let size = inner.the_info().total_length;
            let Some(reservation) = self.core.the_reserve(&digest.value, size) else {
                return Ok(inner);
            };
            let temp_path =
                the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(file) => {
                    let staging = CacheStaging {
                        temp_path,
                        file: Some(file),
                        reservation: Some(reservation),
                        written: 0,
                        #[cfg(test)]
                        before_write: None,
                    };
                    Ok(Box::new(PullThroughSession {
                        inner,
                        value: digest.value.clone(),
                        hasher: Sha256::new(),
                        staging: Some(staging),
                        finished: false,
                    }))
                }
                Err(_) => Ok(inner),
            }
        } else {
            Ok(inner)
        }
    }

    /// Preserves the inner proof and returns its original reservation on misses.
    fn the_verified_source(&self) -> Option<&dyn VerifiedContentSource> {
        self.inner
            .the_verified_source()
            .map(|_| self as &dyn VerifiedContentSource)
    }

    /// Manifest blocks authenticate a pinned local range themselves: no whole
    /// cached-object proof, no admission of fragments, and the same lease check.
    /// A pinned session that covers the whole content -- the whole download
    /// shares this opening with the range route -- is the one exception: it
    /// is admitted on completion, hashed while it flies, like a whole miss.
    async fn open_manifest_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Option<Box<dyn BlobReadSession>>, BlobError> {
        if self.the_entry_freshness(digest) == Some(false) && !self.the_revalidate(digest).await? {
            return Err(BlobError::NotFound);
        }
        if Self::the_digest_is_admissible(digest)
            && let Some(pin) = self.core.the_pin(&digest.value)
        {
            if self.the_read_ceiling().is_some_and(|max| pin.size > max) {
                return Err(BlobError::Unavailable(
                    "cached content exceeds the source read ceiling".into(),
                ));
            }
            match CachedFileSession::open_mode(
                digest.clone(),
                self.the_entry_path(digest),
                request,
                pin,
                || {},
                false,
            )
            .await
            {
                Ok(session) => {
                    self.core.the_touch(&digest.value, false);
                    // The pinned hit reports a corrupt block to its
                    // owner: the entry dies for future reads here,
                    // while the read in progress keeps its source.
                    return Ok(Some(Box::new(PinnedCacheSession {
                        inner: session,
                        value: digest.value.clone(),
                        core: Arc::clone(&self.core),
                    })));
                }
                Err(error @ BlobError::LengthMismatch { .. }) => return Err(error),
                Err(_) => self.core.the_evict(&digest.value),
            }
        }
        let session = self.inner.open_manifest_read(digest, request).await?;
        let Some(session) = session else {
            return Ok(None);
        };
        // A manifest session that covers the whole content is admitted
        // exactly like a whole `open_read` miss: the bytes pass through
        // once, hashed while they fly, and only a complete stream that
        // verifies is published. A fragment is never admitted, and the
        // admission reads the source neither twice nor before serving.
        let (offset, length, total_length) = {
            let info = session.the_info();
            (info.offset, info.length, info.total_length)
        };
        let whole = offset == 0 && length == total_length;
        if whole && Self::the_digest_is_admissible(digest) {
            let Some(reservation) = self.core.the_reserve(&digest.value, total_length) else {
                return Ok(Some(session));
            };
            let temp_path =
                the_tmp_dir(&self.core.config.root).join(format!("{}.part", the_temp_id()));
            return match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(file) => {
                    let staging = CacheStaging {
                        temp_path,
                        file: Some(file),
                        reservation: Some(reservation),
                        written: 0,
                        #[cfg(test)]
                        before_write: None,
                    };
                    Ok(Some(Box::new(PullThroughSession {
                        inner: Box::new(CacheMissSession(session)),
                        value: digest.value.clone(),
                        hasher: Sha256::new(),
                        staging: Some(staging),
                        finished: false,
                    }) as Box<dyn BlobReadSession>))
                }
                Err(_) => Ok(Some(session)),
            };
        }
        Ok(Some(session))
    }

    /// Checks that the content is still the one its digest says.
    ///
    /// An entry whose local copy verifies is `Ok`; a copy that does not
    /// verify is evicted and the DURABLE verdict is reported — the
    /// scrub must learn the truth of the authority, not of the cache.
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        match self.the_entry_freshness(digest) {
            Some(true) => {}
            Some(false) => match self.the_revalidate(digest).await {
                Ok(true) => {}
                Ok(false) => return Err(BlobError::NotFound),
                Err(error) => return Err(error),
            },
            None => return self.inner.verify(digest).await,
        }
        if self.the_local_verified(digest).await.is_some() {
            Ok(())
        } else {
            self.inner.verify(digest).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_origin_reports_the_actual_cache_hit_and_miss() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
            .expect("cache");
        let mut cold = cache
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("cold session");
        assert_eq!(cold.read_origin(), crate::blob::ReadOrigin::Underlying);
        while cold.next_chunk().await.expect("cold read").is_some() {}
        drop(cold);
        let hot = cache
            .open_read(&digest, ReadRequest::the_range(2, 3))
            .await
            .expect("hot session");
        assert_eq!(hot.read_origin(), crate::blob::ReadOrigin::HotCache);
    }

    #[test]
    fn origin_tracker_preserves_mixed_and_unknown_origins() {
        let tracker = crate::blob::ReadOriginTracker::default();
        assert_eq!(tracker.origin(), crate::blob::ReadOrigin::Unknown);
        tracker.observe(crate::blob::ReadOrigin::HotCache);
        tracker.observe(crate::blob::ReadOrigin::Underlying);
        assert_eq!(tracker.origin(), crate::blob::ReadOrigin::Mixed);
        tracker.observe(crate::blob::ReadOrigin::Unknown);
        assert_eq!(tracker.origin(), crate::blob::ReadOrigin::Unknown);
    }

    #[tokio::test]
    async fn cached_range_session_keeps_verified_whole_entry() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
            .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let mut session = cache
            .open_read(&digest, ReadRequest::the_range(2, 3))
            .await
            .expect("range session");
        assert_eq!(
            session.next_chunk().await.expect("read"),
            Some(Bytes::from_static(b"345"))
        );
        assert_eq!(session.next_chunk().await.expect("end"), None);
        drop(session);
        assert_eq!(cache.the_entries(), (1, 8));
    }

    #[tokio::test]
    async fn corrupt_cached_range_session_falls_back_to_source() {
        for bytes in [b"12X45678".as_slice(), b"1234567X".as_slice()] {
            let root = tempfile::tempdir().expect("cache directory");
            let source_root = tempfile::tempdir().expect("source directory");
            let source =
                Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
            let digest = source.put(b"12345678").await.expect("source bytes");
            let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
                .expect("cache");
            cache.get(&digest).await.expect("warm cache");
            std::fs::write(cache.the_entry_path(&digest), bytes).expect("corrupt cache");
            let mut session = cache
                .open_read(&digest, ReadRequest::the_range(2, 3))
                .await
                .expect("source session");
            assert_eq!(
                session.next_chunk().await.expect("read"),
                Some(Bytes::from_static(b"345"))
            );
            assert_eq!(session.next_chunk().await.expect("end"), None);
            assert_eq!(cache.the_entries(), (0, 0));
        }
    }

    #[tokio::test]
    async fn invalid_cached_session_request_preserves_entry() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
            .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let wrong_length = ReadRequest {
            expected_length: Some(9),
            ..ReadRequest::default()
        };
        for request in [ReadRequest::the_range(7, 2), wrong_length] {
            assert!(matches!(
                cache.open_read(&digest, request).await,
                Err(BlobError::LengthMismatch { .. })
            ));
            assert_eq!(cache.the_entries(), (1, 8));
        }
    }

    #[tokio::test]
    async fn cancelled_session_open_keeps_quota_until_file_closes() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(
            source,
            HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
        )
        .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let pin = cache.core.the_pin(&digest.value).expect("pin");
        let path = cache.the_entry_path(&digest);
        let value = digest.value.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(CachedFileSession::open_with(
            digest,
            path,
            ReadRequest::the_range(2, 3),
            pin,
            move || {
                started_tx.send(()).expect("open started");
                release_rx.recv().expect("release open");
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("open timeout")
            .expect("open started");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        cache.core.the_evict(&value);
        assert_eq!(cache.the_entries(), (1, 8));
        assert!(cache.core.the_reserve("other", 8).is_none());
        release_tx.send(()).expect("release open");
        let reservation = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(reservation) = cache.core.the_reserve("other", 8) {
                    break reservation;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("open releases quota");
        drop(reservation);
    }

    #[tokio::test]
    async fn cancelled_cached_session_keeps_quota_until_read_finishes() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(
            source,
            HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
        )
        .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let pin = cache.core.the_pin(&digest.value).expect("pin");
        let mut inner = CachedFileSession::open(
            digest.clone(),
            cache.the_entry_path(&digest),
            ReadRequest::default(),
            pin,
        )
        .await
        .expect("cached session");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        inner.file.as_mut().expect("file").before_read = Some(Box::new(move || {
            started_tx.send(()).expect("reader started");
            release_rx.recv().expect("release reader");
        }));
        let mut session = SelfHealingSession {
            inner,
            value: digest.value.clone(),
            hasher: Sha256::new(),
            core: Arc::clone(&cache.core),
            finished: false,
        };
        let task = tokio::spawn(async move { session.next_chunk().await });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("reader timeout")
            .expect("reader started");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        cache.core.the_evict(&digest.value);
        assert_eq!(cache.the_entries(), (1, 8));
        assert!(cache.core.the_reserve("other", 8).is_none());
        release_tx.send(()).expect("release reader");
        let reservation = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(reservation) = cache.core.the_reserve("other", 8) {
                    break reservation;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader releases quota");
        drop(reservation);
    }

    #[tokio::test]
    async fn cancelled_local_read_keeps_pin_until_worker_closes_file() {
        use std::io::Read;

        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(
            source,
            HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
        )
        .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let pin = cache.core.the_pin(&digest.value).expect("pin");
        let path = cache.the_entry_path(&digest);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(the_read_with_pin(pin, move || {
            let mut file = std::fs::File::open(path)?;
            started_tx.send(()).expect("reader started");
            release_rx.recv().expect("release reader");
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }));
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("reader timeout")
            .expect("reader started");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        cache.core.the_evict(&digest.value);
        assert!(cache.core.the_reserve("other", 8).is_none());
        assert_eq!(cache.the_entries(), (1, 8));
        release_tx.send(()).expect("release reader");
        let reservation = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(reservation) = cache.core.the_reserve("other", 8) {
                    break reservation;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader releases quota");
        drop(reservation);
    }

    #[tokio::test]
    async fn cache_root_lock_excludes_other_instances_and_processes() {
        const CHILD_ROOT: &str = "HODEI_TEST_HOT_CACHE_LOCK_CHILD";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let source_root = tempfile::tempdir().expect("source directory");
            let source =
                Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
            assert!(matches!(
                HotBlobCache::open(source, HotCacheConfig::over(root.into())),
                Err(BlobError::Unavailable(_))
            ));
            return;
        }
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let config = HotCacheConfig::over(root.path().to_path_buf());
        let cache = HotBlobCache::open(source.clone(), config.clone()).expect("first cache");
        assert!(matches!(
            HotBlobCache::open(source.clone(), config.clone()),
            Err(BlobError::Unavailable(_))
        ));
        let child = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "hot_cache::tests::cache_root_lock_excludes_other_instances_and_processes",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root.path())
            .output()
            .expect("run child test");
        assert!(
            child.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        cache.get(&digest).await.expect("warm cache");
        let session = cache
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("cached session");
        drop(cache);
        assert!(matches!(
            HotBlobCache::open(source.clone(), config.clone()),
            Err(BlobError::Unavailable(_))
        ));
        drop(session);
        assert!(HotBlobCache::open(source, config).is_ok());
    }

    #[tokio::test]
    async fn cache_root_lock_outlives_cancelled_write_worker() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let config = HotCacheConfig::over(root.path().to_path_buf());
        let cache = HotBlobCache::open(source.clone(), config.clone()).expect("cache");
        let path = the_tmp_dir(root.path()).join("worker.part");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let staging = CacheStaging {
            temp_path: path.clone(),
            file: Some(std::fs::File::create(&path).expect("staging file")),
            reservation: cache.core.the_reserve("first", 8),
            written: 0,
            before_write: Some(Box::new(move || {
                started_tx.send(()).expect("worker started");
                release_rx.recv().expect("release worker");
            })),
        };
        assert!(staging.reservation.is_some());
        let task = tokio::spawn(the_write_staging(staging, |_| Ok(())));
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("worker timeout")
            .expect("worker started");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        drop(cache);
        assert!(matches!(
            HotBlobCache::open(source.clone(), config.clone()),
            Err(BlobError::Unavailable(_))
        ));
        release_tx.send(()).expect("release worker");
        let reopened = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(cache) = HotBlobCache::open(source.clone(), config.clone()) {
                    break cache;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker releases lock");
        assert!(!path.exists());
        drop(reopened);
    }

    #[tokio::test]
    async fn cancelled_write_keeps_quota_until_the_worker_closes_the_file() {
        let root = tempfile::tempdir().expect("cache directory");
        let core = Arc::new(CacheCore {
            config: HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
            state: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
            _root_lock: None,
        });
        let path = root.path().join("staging");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = crate::blob::FileBlobStore::new(source_root.path()).expect("source store");
        let digest = source.put(b"12345678").await.expect("source bytes");
        let inner = source
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("source session");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let staging = CacheStaging {
            file: Some(std::fs::File::create(&path).expect("staging file")),
            temp_path: path.clone(),
            reservation: core.the_reserve("first", 8),
            written: 0,
            before_write: Some(Box::new(move || {
                let _ = started_tx.send(());
                release_rx.recv().expect("release worker");
            })),
        };
        assert!(staging.reservation.is_some());
        let mut session = PullThroughSession {
            inner,
            value: digest.value,
            hasher: Sha256::new(),
            staging: Some(staging),
            finished: false,
        };
        let task = tokio::spawn(async move { session.next_chunk().await });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("worker starts in time")
            .expect("worker started");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        assert!(path.exists());
        assert!(core.the_reserve("second", 8).is_none());

        release_tx.send(()).expect("release worker");
        let reservation = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(reservation) = core.the_reserve("second", 8) {
                    break reservation;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker releases quota");
        assert!(!path.exists());
        drop(reservation);
    }

    #[tokio::test]
    async fn a_chunk_larger_than_its_reservation_is_not_staged() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = crate::blob::FileBlobStore::new(source_root.path()).expect("source store");
        let digest = source.put(b"12345678").await.expect("source bytes");
        let inner = source
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("source session");
        let core = Arc::new(CacheCore {
            config: HotCacheConfig {
                max_bytes: 4,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
            state: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
            _root_lock: None,
        });
        let path = root.path().join("staging");
        let staging = CacheStaging {
            file: Some(std::fs::File::create(&path).expect("staging file")),
            temp_path: path.clone(),
            reservation: core.the_reserve("first", 4),
            written: 0,
            before_write: None,
        };
        let mut session = PullThroughSession {
            inner,
            value: digest.value,
            hasher: Sha256::new(),
            staging: Some(staging),
            finished: false,
        };
        assert_eq!(
            session.next_chunk().await.expect("source read"),
            Some(Bytes::from_static(b"12345678"))
        );
        assert!(!path.exists());
        assert!(core.the_reserve("second", 4).is_some());
    }

    #[tokio::test]
    async fn surviving_staging_is_counted_and_blocks_new_admissions_after_restart() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let first = source.put(b"123456").await.expect("first object");
        let second = source.put(b"abcdef").await.expect("second object");
        let config = HotCacheConfig {
            max_bytes: 8,
            max_entries: 2,
            ..HotCacheConfig::over(root.path().to_path_buf())
        };
        let cache = HotBlobCache::open(source.clone(), config.clone()).expect("cache");
        assert_eq!(cache.get(&first).await.expect("warm"), b"123456");
        assert_eq!(cache.the_entries(), (1, 6));
        drop(cache);
        let temp = the_tmp_dir(root.path()).join("survivor.part");
        std::fs::write(&temp, b"1234").expect("surviving temporary");

        let cache = HotBlobCache::open(source.clone(), config.clone()).expect("restart");
        {
            let state = cache.core.state.lock().expect("cache state");
            assert_eq!(state.orphaned_bytes, 4);
            assert_eq!(state.orphaned_entries, 1);
            assert!(state.staging_blocked);
        }
        assert_eq!(cache.the_entries(), (0, 0));
        assert_eq!(
            cache.get(&second).await.expect("source fallback"),
            b"abcdef"
        );
        assert_eq!(cache.the_entries(), (0, 0));
        assert!(temp.exists());
        let lock_path = root.path().join(".cache.lock");
        let recovery_lock = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .expect("open recovery lock");
        assert!(recovery_lock.try_lock().is_err());
        assert!(temp.exists());
        drop(cache);
        recovery_lock.try_lock().expect("lock for recovery");
        assert!(matches!(
            HotBlobCache::open(source.clone(), config.clone()),
            Err(BlobError::Unavailable(_))
        ));
        std::fs::remove_file(&temp).expect("remove identified test temporary");
        drop(recovery_lock);

        let cache = HotBlobCache::open(source, config).expect("restart after cleanup");
        assert_eq!(cache.get(&second).await.expect("warm again"), b"abcdef");
        assert_eq!(cache.the_entries(), (1, 6));
    }

    #[tokio::test]
    async fn uninspectable_cache_entries_block_admission_without_deleting_them() {
        for case in 0..5 {
            let root = tempfile::tempdir().expect("cache directory");
            let source_root = tempfile::tempdir().expect("source directory");
            let source =
                Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
            let digest = source.put(b"12345678").await.expect("source bytes");
            let shard = root.path().join("aa");
            let nested = shard.join("bb");
            let problem = match case {
                0 => {
                    std::fs::write(&shard, b"unaccounted").expect("invalid first shard");
                    shard
                }
                1 => {
                    std::fs::create_dir(&shard).expect("first shard");
                    std::fs::write(&nested, b"unaccounted").expect("invalid second shard");
                    nested
                }
                2 => {
                    std::fs::create_dir_all(&nested).expect("shards");
                    let path = nested.join("a".repeat(64));
                    std::fs::create_dir(&path).expect("invalid entry type");
                    path
                }
                3 => {
                    std::fs::create_dir_all(&nested).expect("shards");
                    let path = nested.join("unexpected");
                    std::fs::write(&path, b"unaccounted").expect("unknown entry");
                    path
                }
                _ => {
                    let path = root.path().join("unexpected");
                    std::fs::write(&path, b"unaccounted").expect("unknown root entry");
                    path
                }
            };
            let cache = HotBlobCache::open(
                source,
                HotCacheConfig {
                    max_bytes: 8,
                    max_entries: 1,
                    ..HotCacheConfig::over(root.path().to_path_buf())
                },
            )
            .expect("cache opens conservatively");
            assert!(cache.core.state.lock().expect("state").staging_blocked);
            assert_eq!(
                cache.get(&digest).await.expect("source fallback"),
                b"12345678"
            );
            assert_eq!(cache.the_entries(), (0, 0));
            assert!(problem.exists());
            assert!(cache.core.the_reserve("other", 8).is_none());
        }
    }

    #[test]
    fn unreadable_temporary_directory_is_not_reported_clean() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
            .expect("cache");
        std::fs::remove_dir(the_tmp_dir(root.path())).expect("remove empty test directory");
        assert!(!cache.the_cache_is_clean());
    }

    #[test]
    fn unknown_staging_occupancy_blocks_admission() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        std::fs::create_dir_all(the_tmp_dir(root.path()).join("unknown"))
            .expect("unknown staging entry");
        let cache = HotBlobCache::open(source, HotCacheConfig::over(root.path().to_path_buf()))
            .expect("cache");
        let state = cache.core.state.lock().expect("cache state");
        assert!(state.staging_blocked);
        assert_eq!(state.orphaned_bytes, u64::MAX);
    }

    #[tokio::test]
    async fn failed_entry_removal_keeps_quota_until_removal_succeeds() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(
            source,
            HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
        )
        .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let path = cache.the_entry_path(&digest);
        std::fs::remove_file(&path).expect("replace cached file");
        std::fs::create_dir(&path).expect("make removal fail");
        assert!(cache.core.the_reserve("second", 8).is_none());
        assert_eq!(cache.the_entries(), (1, 8));
        let pin = cache.core.the_pin(&digest.value).expect("entry pin");
        cache.core.the_evict(&digest.value);
        assert_eq!(cache.the_entries(), (1, 8));
        drop(pin);
        assert_eq!(cache.the_entries(), (1, 8));
        assert!(cache.core.the_reserve("second", 8).is_none());
        std::fs::remove_dir(&path).expect("restore removable path");
        assert!(cache.core.the_reserve("second", 8).is_some());
        assert_eq!(cache.the_entries(), (0, 0));
    }

    #[tokio::test]
    async fn quota_is_not_reused_while_entry_removal_is_running() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
        let digest = source.put(b"12345678").await.expect("source bytes");
        let cache = HotBlobCache::open(
            source,
            HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
        )
        .expect("cache");
        cache.get(&digest).await.expect("warm cache");
        let core = Arc::clone(&cache.core);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            core.the_reserve_with("second", 8, |key| {
                started_tx.send(()).expect("signal removal");
                release_rx.recv().expect("release removal");
                core.the_remove_entry(key)
            })
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("removal started");
        assert!(cache.core.state.try_lock().is_err());
        assert!(cache.the_entry_path(&digest).exists());
        release_tx.send(()).expect("release removal");
        let admission = worker.join().expect("worker").expect("reservation");
        assert!(!cache.the_entry_path(&digest).exists());
        assert!(cache.core.the_reserve("third", 8).is_none());
        drop(admission);
        assert!(cache.core.the_reserve("third", 8).is_some());
    }

    #[tokio::test]
    async fn partial_admission_write_retains_quota_if_cleanup_fails() {
        use std::io::Write;

        for cleanup_fails in [false, true] {
            let root = tempfile::tempdir().expect("cache directory");
            let source_root = tempfile::tempdir().expect("source directory");
            let source =
                Arc::new(crate::blob::FileBlobStore::new(source_root.path()).expect("source"));
            let bytes = b"12345678";
            let digest = source.put(bytes).await.expect("source bytes");
            let cache = HotBlobCache::open(
                source,
                HotCacheConfig {
                    max_bytes: 8,
                    max_entries: 1,
                    ..HotCacheConfig::over(root.path().to_path_buf())
                },
            )
            .expect("cache");
            let mut leftover = None;
            cache.the_admit_with(&digest, bytes, |file, path| {
                file.write_all(&bytes[..4])?;
                assert!(cache.core.the_reserve("other", 8).is_none());
                if cleanup_fails {
                    let moved = path.with_extension("moved");
                    std::fs::rename(path, &moved)?;
                    std::fs::create_dir(path)?;
                    std::fs::rename(moved, path.join("partial"))?;
                    leftover = Some(path.to_path_buf());
                }
                Err(std::io::Error::other("injected partial write failure"))
            });
            assert_eq!(cache.the_entries(), (0, 0));
            assert!(!cache.the_entry_path(&digest).exists());
            if let Some(path) = leftover {
                assert_eq!(
                    std::fs::read(path.join("partial")).expect("partial bytes"),
                    &bytes[..4]
                );
                assert!(cache.core.the_reserve("other", 8).is_none());
                assert_eq!(cache.get(&digest).await.expect("source fallback"), bytes);
                assert_eq!(cache.the_entries(), (0, 0));
            } else {
                assert!(cache.the_cache_is_clean());
                assert!(cache.core.the_reserve("other", 8).is_some());
                assert_eq!(
                    cache.get(&digest).await.expect("source and admission"),
                    bytes
                );
                assert_eq!(cache.the_entries(), (1, 8));
            }
        }
    }

    #[test]
    fn failed_staging_removal_keeps_its_quota_charged() {
        let root = tempfile::tempdir().expect("cache directory");
        let core = Arc::new(CacheCore {
            config: HotCacheConfig {
                max_bytes: 8,
                max_entries: 1,
                ..HotCacheConfig::over(root.path().to_path_buf())
            },
            state: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
            _root_lock: None,
        });
        let staging = CacheStaging {
            temp_path: root.path().to_path_buf(),
            file: None,
            reservation: core.the_reserve("first", 8),
            written: 0,
            before_write: None,
        };
        assert!(staging.reservation.is_some());
        drop(staging);
        assert!(core.the_reserve("second", 8).is_none());
    }

    struct GatedGetSource {
        inner: crate::blob::FileBlobStore,
        calls: AtomicUsize,
        gates: Mutex<HashMap<usize, FlightGate>>,
    }

    /// A started signal and a release notify, one per gated source call.
    struct FlightGate {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        release: Arc<tokio::sync::Notify>,
    }

    impl GatedGetSource {
        fn new(inner: crate::blob::FileBlobStore) -> Arc<Self> {
            Arc::new(Self {
                inner,
                calls: AtomicUsize::new(0),
                gates: Mutex::new(HashMap::new()),
            })
        }

        fn gate_call(
            &self,
            call_index: usize,
        ) -> (tokio::sync::oneshot::Receiver<()>, Arc<tokio::sync::Notify>) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let release = Arc::new(tokio::sync::Notify::new());
            self.gates.lock().expect("gates lock").insert(
                call_index,
                FlightGate {
                    started: Some(started_tx),
                    release: Arc::clone(&release),
                },
            );
            (started_rx, release)
        }
    }

    #[async_trait::async_trait]
    impl BlobStore for GatedGetSource {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }

        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            self.get_with(digest, ReadPolicy::Verify).await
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
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.gates.lock().expect("gates lock").remove(&call);
            if let Some(gate) = gate {
                if let Some(started) = gate.started {
                    let _ = started.send(());
                }
                gate.release.notified().await;
            }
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
    }

    #[tokio::test]
    async fn singleflight_leader_cancellation_recovers_queued_waiter_and_cleans_inflight() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = GatedGetSource::new(
            crate::blob::FileBlobStore::new(source_root.path()).expect("source"),
        );
        let bytes = b"singleflight-leader-cancel-payload".to_vec();
        let digest = source.put(&bytes).await.expect("source bytes");
        let (first_started, _never_release) = source.gate_call(0);
        let cache = Arc::new(
            HotBlobCache::open(
                Arc::clone(&source) as Arc<dyn BlobStore>,
                HotCacheConfig::over(root.path().to_path_buf()),
            )
            .expect("cache"),
        );

        let leader_cache = Arc::clone(&cache);
        let leader_digest = digest.clone();
        let leader = tokio::spawn(async move { leader_cache.get(&leader_digest).await });
        tokio::time::timeout(Duration::from_secs(5), first_started)
            .await
            .expect("leader start timeout")
            .expect("leader started");

        let waiter_cache = Arc::clone(&cache);
        let waiter_digest = digest.clone();
        let waiter = tokio::spawn(async move { waiter_cache.get(&waiter_digest).await });

        // Wait until the queued waiter has joined the singleflight entry.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiters = cache
                    .core
                    .inflight
                    .lock()
                    .expect("inflight lock")
                    .get(&digest.value)
                    .map(|flight| flight.waiters.load(Ordering::SeqCst));
                if waiters == Some(2) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter joined singleflight");
        tokio::task::yield_now().await;

        leader.abort();
        assert!(matches!(leader.await, Err(error) if error.is_cancelled()));

        let served = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter timeout")
            .expect("waiter task")
            .expect("waiter recovers cleanly");
        assert_eq!(served, bytes);
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        assert!(
            cache
                .core
                .inflight
                .lock()
                .expect("inflight lock")
                .is_empty(),
            "inflight map must be empty after waiter completes"
        );
        assert_eq!(cache.the_entries(), (1, bytes.len() as u64));

        // Subsequent read hits cache without touching origin again.
        assert_eq!(cache.get(&digest).await.expect("cached hit"), bytes);
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn completed_singleflight_removes_inflight_immediately_under_zero_lease() {
        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = GatedGetSource::new(
            crate::blob::FileBlobStore::new(source_root.path()).expect("source"),
        );
        let bytes = vec![0x42u8; 64];
        let digest = source.put(&bytes).await.expect("source bytes");
        let (first_started, release_first) = source.gate_call(0);
        let cache = Arc::new(
            HotBlobCache::open(
                Arc::clone(&source) as Arc<dyn BlobStore>,
                HotCacheConfig {
                    max_bytes: 16,
                    max_entries: 4,
                    entry_lease: Duration::ZERO,
                    ..HotCacheConfig::over(root.path().to_path_buf())
                },
            )
            .expect("cache"),
        );

        let leader_cache = Arc::clone(&cache);
        let leader_digest = digest.clone();
        let leader = tokio::spawn(async move { leader_cache.get(&leader_digest).await });
        tokio::time::timeout(Duration::from_secs(5), first_started)
            .await
            .expect("leader start timeout")
            .expect("leader started");

        // Hold an extra flight guard simulating a queued waiter that has not
        // yet dropped its guard after the leader finishes.
        let pinned_waiter = {
            let inflight = cache.core.inflight.lock().expect("inflight lock");
            let flight = Arc::clone(inflight.get(&digest.value).expect("active flight"));
            flight.waiters.fetch_add(1, Ordering::Relaxed);
            CacheFlight {
                core: Arc::clone(&cache.core),
                value: digest.value.clone(),
                flight,
            }
        };

        release_first.notify_one();
        let served = tokio::time::timeout(Duration::from_secs(5), leader)
            .await
            .expect("leader finish timeout")
            .expect("leader task")
            .expect("leader succeeds");
        assert_eq!(served, bytes);
        assert_eq!(
            cache.the_entries(),
            (0, 0),
            "oversized object is uncacheable"
        );
        assert!(
            cache
                .core
                .inflight
                .lock()
                .expect("inflight lock")
                .is_empty(),
            "completed flight must be removed immediately even while an earlier guard lives"
        );

        // Delete object at origin while the earlier guard is still alive:
        // a new caller must hit origin and observe NotFound, never stale bytes.
        std::fs::remove_file(source.inner.the_path_of(&digest)).expect("delete origin blob");
        assert!(matches!(cache.get(&digest).await, Err(BlobError::NotFound)));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);

        // Restore object and start a brand new flight, then drop the stale guard:
        // Arc::ptr_eq must prevent the stale drop from removing the newer flight.
        source.put(&bytes).await.expect("restore origin blob");
        let (third_started, release_third) = source.gate_call(2);
        let next_cache = Arc::clone(&cache);
        let next_digest = digest.clone();
        let next_flight = tokio::spawn(async move { next_cache.get(&next_digest).await });
        tokio::time::timeout(Duration::from_secs(5), third_started)
            .await
            .expect("third call start timeout")
            .expect("third call started");

        drop(pinned_waiter);
        assert!(
            cache
                .core
                .inflight
                .lock()
                .expect("inflight lock")
                .contains_key(&digest.value),
            "dropping a stale flight guard must not remove a newer flight"
        );

        release_third.notify_one();
        let next_served = tokio::time::timeout(Duration::from_secs(5), next_flight)
            .await
            .expect("third call finish timeout")
            .expect("third task")
            .expect("third call succeeds");
        assert_eq!(next_served, bytes);
        assert!(
            cache
                .core
                .inflight
                .lock()
                .expect("inflight lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn non_sha256_digests_never_collide_with_cached_sha256_entries() {
        struct AlgorithmSpySource {
            inner: crate::blob::FileBlobStore,
            non_sha256_calls: AtomicUsize,
            sha256_gets: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl BlobStore for AlgorithmSpySource {
            async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
                self.inner.put(bytes).await
            }

            async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
                self.get_with(digest, ReadPolicy::Verify).await
            }

            async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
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
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
                self.sha256_gets.fetch_add(1, Ordering::SeqCst);
                self.inner.get_with(digest, policy).await
            }

            async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
                self.inner.length(digest).await
            }

            async fn read_range(
                &self,
                digest: &ContentDigest,
                offset: u64,
                length: u64,
            ) -> Result<Vec<u8>, BlobError> {
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
                self.inner.read_range(digest, offset, length).await
            }

            async fn open_read(
                &self,
                digest: &ContentDigest,
                request: ReadRequest,
            ) -> Result<Box<dyn BlobReadSession>, BlobError> {
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
                self.inner.open_read(digest, request).await
            }

            async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
                if digest.algorithm != DigestAlgorithm::Sha256 {
                    self.non_sha256_calls.fetch_add(1, Ordering::SeqCst);
                    return Err(BlobError::UnsupportedAlgorithm(
                        digest.algorithm.to_string(),
                    ));
                }
                self.inner.verify(digest).await
            }
        }

        let root = tempfile::tempdir().expect("cache directory");
        let source_root = tempfile::tempdir().expect("source directory");
        let source = Arc::new(AlgorithmSpySource {
            inner: crate::blob::FileBlobStore::new(source_root.path()).expect("source"),
            non_sha256_calls: AtomicUsize::new(0),
            sha256_gets: AtomicUsize::new(0),
        });
        let bytes = b"12345678".to_vec();
        let sha256_digest = source.put(&bytes).await.expect("source bytes");
        let cache = HotBlobCache::open(
            Arc::clone(&source) as Arc<dyn BlobStore>,
            HotCacheConfig::over(root.path().to_path_buf()),
        )
        .expect("cache");

        assert_eq!(cache.get(&sha256_digest).await.expect("warm sha256"), bytes);
        assert_eq!(cache.the_entries(), (1, 8));
        assert_eq!(source.sha256_gets.load(Ordering::SeqCst), 1);

        // Same hex value string, different algorithm: every lookup must bypass
        // the cache without hitting or evicting the cached SHA-256 entry.
        let colliding = ContentDigest {
            algorithm: DigestAlgorithm::Sha512,
            value: sha256_digest.value.clone(),
        };
        assert!(matches!(
            cache.exists(&colliding).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert!(matches!(
            cache.length(&colliding).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert!(matches!(
            cache.read_range(&colliding, 0, 4).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert!(matches!(
            cache.open_read(&colliding, ReadRequest::default()).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert!(matches!(
            cache.get(&colliding).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert!(matches!(
            cache.verify(&colliding).await,
            Err(BlobError::UnsupportedAlgorithm(_))
        ));
        assert_eq!(
            source.non_sha256_calls.load(Ordering::SeqCst),
            6,
            "all six non-SHA-256 operations must bypass the cache to the source"
        );

        // The SHA-256 entry remains cached and serves locally.
        assert_eq!(cache.the_entries(), (1, 8));
        assert_eq!(
            cache.get(&sha256_digest).await.expect("sha256 still hot"),
            bytes
        );
        assert_eq!(source.sha256_gets.load(Ordering::SeqCst), 1);
    }
}
