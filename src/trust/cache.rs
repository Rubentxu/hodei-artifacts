//! The admission cache of the trusted channel.
//!
//! The grant ledger lives in the database, and every request on the trusted
//! channel used to be a read of it. This cache stores **only affirmative
//! answers**: an active, fresh grant exempts from asking again;
//! everything else --absence, a ledger failure-- is read live every time, so
//! that no unknown state becomes a permit by cache
//! inertia.
//!
//! The rules that make it safe:
//!
//! - **Keyed by identity, not by name**: account, repository and
//!   digest. A tag that moves to other bytes queries a different key
//!   and does not inherit the old grant.
//! - **Expiration**: each entry lives for a `ttl`; after that the cache goes
//!   back to asking the ledger. It is the staleness ceiling between
//!   instances that do not share writes.
//! - **Invalidation on relevant change**: every write that goes through
//!   here --grant or revocation-- sweeps the entries it touches. A
//!   revocation by this instance is noticed on the next request,
//!   as when there was no cache.
//! - **Generation against in-flight reads**: each write bumps a
//!   counter *before* touching the ledger, and a read whose ledger
//!   answered after that bump does not insert its snapshot: a confirmed
//!   revocation cannot be masked by the late insertion of a
//!   read that started earlier, nor a re-grant buried by the old
//!   snapshot. The bound: a concurrent write costs at most one extra
//!   read of the ledger, never a stale permit. A download already
//!   started is served with the grant that admitted its request --the
//!   revocation cuts new requests, not those already in flight--,
//!   exactly as without a cache.
//! - **Bounded by entries (HSP-330)**: the cache holds at most
//!   `capacity` grants (`trust.cache_max_entries`). Every hit and every
//!   insertion stamps the entry atomically with the next value of a strictly
//!   increasing counter, so hot hits run under a shared read lock without
//!   blocking concurrent readers. When a new key finds the cache full of live
//!   entries, a lazy min-heap keyed by recency stamp evicts the **least
//!   recently used** entry (smallest stamp, unique, hence deterministic and
//!   independent of hash order). Expired entries are tracked in a separate
//!   insertion-order queue (monotonic because all entries share the same
//!   `ttl`), checked in O(1) on lookup and pruned in bounded O(1) work on
//!   insertion before any live entry is evicted. The bound is a memory bound,
//!   not a trust decision: an evicted key behaves exactly like an absence
//!   --the live ledger is read again--, never like a permit, and a read of
//!   the ledger is also what the watermark would have forced. Eviction only
//!   ever removes entries, so it cannot keep a revoked trust alive nor make a
//!   revocation be missed.
//! - **Invalidation watermark (HSP-146 / HSP-320)**: this cache is the
//!   only per-process state that can serve a revoked trust, and nodes
//!   that share one Dgraph do not share it. Waiting for the `ttl` would
//!   leave a revoked trust honored for up to 60 s by every other node.
//!   Instead, before serving from an entry the cache reads the
//!   authority's revocation watermark (the count of durable `revoked`
//!   events, which only moves forward) and compares it with the one
//!   stamped on the entry when its authoritative read began; if the
//!   world moved, the entry falls and the ledger is read live. The
//!   watermark read is itself leased for `verify`, so the **bound** on
//!   how long a node may keep honoring a trust revoked by another node
//!   is `verify` plus one probe round trip (`verify = 0` is the strict
//!   profile: every request probes, the cache only shortens the read,
//!   never the exposure). The hard rule: **losing the signal never
//!   renews an ALLOW** --if the watermark cannot be read the whole
//!   cache is dropped, the lease is discarded and the request answers
//!   from the live ledger, which if also down is `Unavailable`--. A
//!   ledger that declares no watermark (`Ok(None)`) keeps the plain
//!   `ttl` semantics.

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_catalog::{CatalogError, TrustGrant, TrustLedger};
use hodei_evidence::ContentDigest;

/// The default duration of an entry: how long a revocation made by
/// another instance can take to be noticed.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);

/// How many grants the cache keeps in memory at most
/// (`trust.cache_max_entries`).
///
/// A memory bound, not a security one: evicting costs an extra read of the
/// live ledger; letting the cache grow costs memory proportional to the
/// number of distinct digests clients ask about.
pub const DEFAULT_CAPACITY: usize = 65_536;

/// The default lease of the watermark check: how often the cache asks the
/// shared authority whether the world of invalidations moved. It is the
/// staleness bound between nodes (the `ttl` stays the bound of the path
/// without signal); `0` is the strict profile.
pub const DEFAULT_VERIFY: Duration = Duration::from_secs(5);

/// Maximum expired entries pruned per insertion.
///
/// Because every entry is inserted with the same `ttl` under the store lock,
/// the expiration list stays ordered by `expires_at`: checking its head is
/// O(1). A single expired pop already frees a slot below `capacity` (preventing
/// unnecessary eviction of live entries), and a small bounded budget drains
/// bursts of expired entries smoothly without causing tail-latency spikes.
const PRUNE_BUDGET_PER_INSERT: usize = 16;

/// The key of a cached decision: the identity under which the ledger
/// grants --account, repository and digest--, not the name the
/// client asked by.
#[derive(PartialEq, Eq)]
struct Key {
    account: String,
    repository: String,
    digest: ContentDigest,
}

/// Shared key handle stored in both the hash index and its arena slot so an
/// insertion allocates the identity once and hot lookups allocate nothing.
#[derive(Clone, PartialEq, Eq)]
struct SharedKey(Arc<Key>);

impl SharedKey {
    fn new(account: &str, repository: &str, digest: &ContentDigest) -> Self {
        Self(Arc::new(Key {
            account: account.to_string(),
            repository: repository.to_string(),
            digest: digest.clone(),
        }))
    }

    fn account(&self) -> &str {
        &self.0.account
    }

    fn repository(&self) -> &str {
        &self.0.repository
    }
}

trait KeyRef {
    fn parts(&self) -> (&str, &str, &ContentDigest);
}

impl KeyRef for Key {
    fn parts(&self) -> (&str, &str, &ContentDigest) {
        (&self.account, &self.repository, &self.digest)
    }
}

struct KeyLookup<'a>(&'a str, &'a str, &'a ContentDigest);

impl KeyRef for KeyLookup<'_> {
    fn parts(&self) -> (&str, &str, &ContentDigest) {
        (self.0, self.1, self.2)
    }
}

fn hash_key_parts<H: Hasher>(parts: (&str, &str, &ContentDigest), state: &mut H) {
    parts.0.hash(state);
    parts.1.hash(state);
    parts.2.hash(state);
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_key_parts(self.parts(), state);
    }
}

impl Hash for SharedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<'a> Borrow<dyn KeyRef + 'a> for SharedKey {
    fn borrow(&self) -> &(dyn KeyRef + 'a) {
        self.0.as_ref()
    }
}

impl PartialEq for dyn KeyRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn KeyRef + '_ {}

impl Hash for dyn KeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_key_parts(self.parts(), state);
    }
}

/// An active grant with the time at which it stops being trustworthy.
struct Entry {
    /// Stored behind `Arc` so hot hits only bump a refcount under the read
    /// lock and clone the `TrustGrant` strings after releasing it.
    grant: Arc<TrustGrant>,
    expires_at: Instant,
    /// The watermark observed right before the authoritative read that
    /// produced this entry. `None` is a ledger without signal: the `ttl`
    /// rules.
    stamp: Option<u64>,
    /// Strictly increasing recency stamp updated atomically on hits so hot
    /// reads never require an exclusive write lock.
    used: AtomicU64,
}

/// Prev/next slot indices for the insertion-order expiration list.
#[derive(Default, Clone, Copy)]
struct Links {
    prev: Option<usize>,
    next: Option<usize>,
}

/// One occupied slot in the bounded cache arena.
struct Slot {
    key: SharedKey,
    entry: Entry,
    /// The recency stamp currently representing this slot in `lru_heap`.
    in_heap_used: u64,
    /// Insertion/expiration order: `exp_head` has the earliest `expires_at`,
    /// `exp_tail` has the latest.
    exp: Links,
}

/// Outcome of a read-locked lookup.
enum LookupResult {
    /// Entry is live, watermark-fresh and active at the requested time.
    Hit(Arc<TrustGrant>),
    /// Entry exists but has expired or carries a stale watermark; caller
    /// upgrades to a write lock to remove it.
    Stale,
    /// Entry is absent or its grant validity does not cover `at`.
    Miss,
}

/// Bounded cache store with O(1) shared-read lookup, O(1) bounded expiration
/// pruning and deterministic LRU eviction via a lazy min-heap.
struct CacheStore {
    capacity: usize,
    index: HashMap<SharedKey, usize>,
    slots: Vec<Option<Slot>>,
    free_list: Vec<usize>,
    /// Min-heap of `(in_heap_used, slot_idx)`. Hot hits advance `entry.used`
    /// atomically without mutating the heap; eviction lazily re-inserts
    /// touched entries until the true global minimum surfaces.
    lru_heap: BinaryHeap<Reverse<(u64, usize)>>,
    exp_head: Option<usize>,
    exp_tail: Option<usize>,
}

impl CacheStore {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            index: HashMap::new(),
            slots: Vec::new(),
            free_list: Vec::new(),
            lru_heap: BinaryHeap::new(),
            exp_head: None,
            exp_tail: None,
        }
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn clear(&mut self) {
        self.index.clear();
        self.slots.clear();
        self.free_list.clear();
        self.lru_heap.clear();
        self.exp_head = None;
        self.exp_tail = None;
    }

    fn slot(&self, idx: usize) -> &Slot {
        self.slots[idx]
            .as_ref()
            .expect("indexed cache slot must be occupied")
    }

    fn slot_mut(&mut self, idx: usize) -> &mut Slot {
        self.slots[idx]
            .as_mut()
            .expect("indexed cache slot must be occupied")
    }

    fn exp_push_back(&mut self, idx: usize) {
        let old_tail = self.exp_tail;
        {
            let slot = self.slot_mut(idx);
            slot.exp.prev = old_tail;
            slot.exp.next = None;
        }
        match old_tail {
            Some(tail) => self.slot_mut(tail).exp.next = Some(idx),
            None => self.exp_head = Some(idx),
        }
        self.exp_tail = Some(idx);
    }

    fn exp_detach(&mut self, idx: usize) {
        let links = self.slot(idx).exp;
        match links.prev {
            Some(prev) => self.slot_mut(prev).exp.next = links.next,
            None => self.exp_head = links.next,
        }
        match links.next {
            Some(next) => self.slot_mut(next).exp.prev = links.prev,
            None => self.exp_tail = links.prev,
        }
        self.slot_mut(idx).exp = Links::default();
    }

    fn exp_move_to_back(&mut self, idx: usize) {
        if self.exp_tail == Some(idx) {
            return;
        }
        self.exp_detach(idx);
        self.exp_push_back(idx);
    }

    fn remove_slot(&mut self, idx: usize) {
        self.exp_detach(idx);
        if let Some(slot) = self.slots[idx].take() {
            self.index.remove(&slot.key);
            self.free_list.push(idx);
        }
        if self.index.is_empty() {
            self.lru_heap.clear();
        }
    }

    fn remove_by_ref(&mut self, account: &str, repository: &str, digest: &ContentDigest) {
        let lookup = KeyLookup(account, repository, digest);
        if let Some(&idx) = self.index.get(&lookup as &dyn KeyRef) {
            self.remove_slot(idx);
        }
    }

    fn remove_if_stale(
        &mut self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        signal: Signal,
        now: Instant,
    ) {
        let lookup = KeyLookup(account, repository, digest);
        let Some(&idx) = self.index.get(&lookup as &dyn KeyRef) else {
            return;
        };
        let entry = &self.slot(idx).entry;
        let expired = entry.expires_at <= now;
        let watermark_matches = match (entry.stamp, signal) {
            (Some(seen), Signal::Current(mark)) => seen == mark,
            (None, Signal::Silent) => true,
            _ => false,
        };
        if expired || !watermark_matches {
            self.remove_slot(idx);
        }
    }

    fn prune_expired_up_to(&mut self, now: Instant, limit: usize) {
        for _ in 0..limit {
            let Some(head) = self.exp_head else {
                break;
            };
            if self.slot(head).entry.expires_at <= now {
                self.remove_slot(head);
            } else {
                break;
            }
        }
    }

    fn prune_all_expired(&mut self, now: Instant) {
        while let Some(head) = self.exp_head {
            if self.slot(head).entry.expires_at <= now {
                self.remove_slot(head);
            } else {
                break;
            }
        }
    }

    /// Rebuilds the heap when stale entries from removals accumulate past 2x
    /// capacity, keeping auxiliary heap memory strictly O(capacity).
    fn compact_heap_if_needed(&mut self) {
        let limit = self.capacity.saturating_mul(2).max(64);
        if self.lru_heap.len() <= limit {
            return;
        }
        self.lru_heap.clear();
        let mut cursor = self.exp_head;
        while let Some(idx) = cursor {
            let next = self.slot(idx).exp.next;
            let actual_used = {
                let slot = self.slot_mut(idx);
                let used = slot.entry.used.load(Ordering::Relaxed);
                slot.in_heap_used = used;
                used
            };
            self.lru_heap.push(Reverse((actual_used, idx)));
            cursor = next;
        }
    }

    /// Evicts the exact least recently used live entry (smallest `entry.used`).
    fn evict_lru(&mut self) {
        while let Some(Reverse((heap_used, idx))) = self.lru_heap.pop() {
            let Some(slot) = self.slots.get_mut(idx).and_then(|s| s.as_mut()) else {
                continue;
            };
            if slot.in_heap_used != heap_used {
                continue;
            }
            let actual_used = slot.entry.used.load(Ordering::Relaxed);
            if actual_used == heap_used {
                self.remove_slot(idx);
                return;
            }
            slot.in_heap_used = actual_used;
            self.lru_heap.push(Reverse((actual_used, idx)));
        }
    }

    /// O(1) hot-path lookup under a shared read lock: verifies TTL expiration,
    /// watermark match and grant validity for the queried key only.
    #[allow(clippy::too_many_arguments)]
    fn lookup(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        at: DateTime<Utc>,
        signal: Signal,
        now: Instant,
        clock: &AtomicU64,
    ) -> LookupResult {
        let lookup = KeyLookup(account, repository, digest);
        let Some(&idx) = self.index.get(&lookup as &dyn KeyRef) else {
            return LookupResult::Miss;
        };
        let entry = &self.slot(idx).entry;
        if entry.expires_at <= now {
            return LookupResult::Stale;
        }
        let watermark_matches = match (entry.stamp, signal) {
            (Some(seen), Signal::Current(mark)) => seen == mark,
            (None, Signal::Silent) => true,
            // A mismatch of signal kinds: the closed side is to read again.
            _ => false,
        };
        if !watermark_matches {
            return LookupResult::Stale;
        }
        if !entry.grant.is_active_at(at) {
            return LookupResult::Miss;
        }
        // Only an entry that actually serves counts as used.
        let tick = clock.fetch_add(1, Ordering::Relaxed);
        entry.used.fetch_max(tick, Ordering::Relaxed);
        LookupResult::Hit(Arc::clone(&entry.grant))
    }

    /// Inserts under the bound.
    ///
    /// Expired entries at the head of the monotonic expiration list are pruned
    /// first (bounded to `PRUNE_BUDGET_PER_INSERT`), so an expired entry frees
    /// room before any live entry is considered for eviction. Replacing an
    /// existing key never evicts; a new key in a full live store evicts the
    /// deterministic LRU entry.
    fn insert(&mut self, key: SharedKey, entry: Entry, used: u64, now: Instant) {
        self.prune_expired_up_to(now, PRUNE_BUDGET_PER_INSERT);
        if let Some(&idx) = self.index.get(&key) {
            self.slot_mut(idx).entry = entry;
            self.exp_move_to_back(idx);
            return;
        }
        if self.index.len() >= self.capacity {
            self.evict_lru();
        }
        let slot = Slot {
            key: key.clone(),
            entry,
            in_heap_used: used,
            exp: Links::default(),
        };
        let idx = if let Some(free) = self.free_list.pop() {
            self.slots[free] = Some(slot);
            free
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(slot));
            idx
        };
        self.index.insert(key, idx);
        self.exp_push_back(idx);
        self.lru_heap.push(Reverse((used, idx)));
        self.compact_heap_if_needed();
    }

    /// Removes entries that are expired or rejected by `keep`, used by
    /// decision-scoped revocations.
    fn retain(&mut self, now: Instant, mut keep: impl FnMut(&SharedKey, &Entry) -> bool) {
        let mut cursor = self.exp_head;
        while let Some(idx) = cursor {
            let next = self.slot(idx).exp.next;
            let should_keep = {
                let slot = self.slot(idx);
                slot.entry.expires_at > now && keep(&slot.key, &slot.entry)
            };
            if !should_keep {
                self.remove_slot(idx);
            }
            cursor = next;
        }
    }

    #[cfg(test)]
    fn assert_invariants(&self) {
        assert!(
            self.index.len() <= self.capacity,
            "index len {} exceeds capacity {}",
            self.index.len(),
            self.capacity
        );
        assert!(
            self.slots.len() <= self.capacity,
            "arena slots {} exceeds capacity {}",
            self.slots.len(),
            self.capacity
        );
        let occupied = self.slots.iter().filter(|slot| slot.is_some()).count();
        assert_eq!(occupied, self.index.len(), "occupied slots match index");
        assert_eq!(
            occupied + self.free_list.len(),
            self.slots.len(),
            "occupied + free_list == slots.len()"
        );
        let heap_limit = self.capacity.saturating_mul(2).max(64);
        assert!(
            self.lru_heap.len() <= heap_limit,
            "lru_heap len {} exceeds bound {heap_limit}",
            self.lru_heap.len()
        );

        // Verify expiration doubly-linked list structure and monotonic ordering.
        let mut visited = 0usize;
        let mut prev = None;
        let mut prev_exp: Option<Instant> = None;
        let mut cursor = self.exp_head;
        let mut last = None;
        while let Some(idx) = cursor {
            let slot = self.slot(idx);
            assert_eq!(slot.exp.prev, prev, "exp prev pointer matches");
            assert_eq!(
                self.index.get(&slot.key),
                Some(&idx),
                "index points back to slot"
            );
            if let Some(earlier) = prev_exp {
                assert!(
                    earlier <= slot.entry.expires_at,
                    "exp list must be non-decreasing in expires_at"
                );
            }
            assert!(
                slot.in_heap_used <= slot.entry.used.load(Ordering::Relaxed),
                "heap stamp must never exceed actual recency stamp"
            );
            prev_exp = Some(slot.entry.expires_at);
            prev = Some(idx);
            last = Some(idx);
            cursor = slot.exp.next;
            visited += 1;
            assert!(visited <= self.capacity, "exp list must not cycle");
        }
        assert_eq!(visited, self.index.len(), "exp list visits all live slots");
        assert_eq!(last, self.exp_tail, "exp_tail matches end of list");
    }
}

/// What the shared authority said about the watermark.
#[derive(Clone, Copy)]
enum Signal {
    /// The confirmed watermark. An entry stamped with another value was
    /// born before the world moved and falls.
    Current(u64),
    /// The ledger declares no watermark (`Ok(None)`): plain `ttl`.
    Silent,
    /// The probe failed. Nothing cached is renewed.
    Lost,
}

/// The local state of the signal: the last watermark the authority
/// confirmed and when. `checked == None` means "never": the next request
/// probes.
struct SignalState {
    checked: Option<Instant>,
    mark: Signal,
    /// Bumped by every settlement and every local write; a probe is only
    /// applied if the epoch it began under is still the current one.
    epoch: u64,
}

const LEASE_NONE: u8 = 0;
const LEASE_SILENT: u8 = 1;
const LEASE_CURRENT: u8 = 2;

/// Lock-free read-only snapshot of a standing watermark lease.
///
/// Updates are always performed while holding the `signal` mutex, so there is
/// at most one writer at a time. Readers validate an even/odd sequence counter
/// around relaxed atomic loads and fall back to the `signal` mutex on any
/// concurrent update, lease expiry, lost signal or zero `verify` duration.
struct SignalLease {
    origin: Instant,
    seq: AtomicU64,
    until_ns: AtomicU64,
    mark: AtomicU64,
    kind: AtomicU8,
}

impl SignalLease {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            seq: AtomicU64::new(0),
            until_ns: AtomicU64::new(0),
            mark: AtomicU64::new(0),
            kind: AtomicU8::new(LEASE_NONE),
        }
    }

    fn publish(&self, checked: Option<Instant>, verify: Duration, signal: Signal) {
        let (until_ns, kind, mark) = match (checked, signal) {
            (Some(checked), Signal::Current(mark)) if !verify.is_zero() => {
                match u64::try_from(
                    checked
                        .saturating_duration_since(self.origin)
                        .saturating_add(verify)
                        .as_nanos(),
                ) {
                    Ok(ns) if ns > 0 => (ns, LEASE_CURRENT, mark),
                    _ => (0, LEASE_NONE, 0),
                }
            }
            (Some(checked), Signal::Silent) if !verify.is_zero() => {
                match u64::try_from(
                    checked
                        .saturating_duration_since(self.origin)
                        .saturating_add(verify)
                        .as_nanos(),
                ) {
                    Ok(ns) if ns > 0 => (ns, LEASE_SILENT, 0),
                    _ => (0, LEASE_NONE, 0),
                }
            }
            _ => (0, LEASE_NONE, 0),
        };
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.until_ns.store(until_ns, Ordering::Relaxed);
        self.mark.store(mark, Ordering::Relaxed);
        self.kind.store(kind, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    fn clear(&self) {
        self.publish(None, Duration::ZERO, Signal::Lost);
    }

    fn load_if_valid(&self, now: Instant) -> Option<Signal> {
        let seq1 = self.seq.load(Ordering::Acquire);
        if seq1 & 1 != 0 {
            return None;
        }
        let until_ns = self.until_ns.load(Ordering::Relaxed);
        let now_ns = u64::try_from(now.saturating_duration_since(self.origin).as_nanos()).ok()?;
        if until_ns == 0 || now_ns >= until_ns {
            return None;
        }
        let kind = self.kind.load(Ordering::Relaxed);
        let mark = self.mark.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let seq2 = self.seq.load(Ordering::Relaxed);
        if seq1 != seq2 {
            return None;
        }
        match kind {
            LEASE_CURRENT => Some(Signal::Current(mark)),
            LEASE_SILENT => Some(Signal::Silent),
            _ => None,
        }
    }
}

/// The ledger wrapped in a positives-only cache.
///
/// It is just another `TrustLedger`: the service state does not distinguish, and the
/// read paths keep calling `admit` just as when there was no
/// cache. Writes invalidate themselves because they pass through here.
pub struct CachedTrustLedger {
    inner: Arc<dyn TrustLedger>,
    ttl: Duration,
    /// Strictly increasing recency clock stamped atomically on hits and insertions.
    clock: AtomicU64,
    /// How often the shared authority's watermark is probed.
    verify: Duration,
    admitted: RwLock<CacheStore>,
    /// The last confirmed watermark and its confirmation time. A separate
    /// lock from the map: the probe is a cheap read, the map is the
    /// cached permit.
    signal: Mutex<SignalState>,
    /// Lock-free hot-path view of `signal` while a lease stands.
    lease: SignalLease,
    /// The counter that every write bumps before touching the ledger. An
    /// in-flight read that saw a generation different from the current one
    /// when the ledger answered it does not insert its snapshot: it may be
    /// stale --the revocation or re-grant is already firm--.
    generation: AtomicU64,
}

impl CachedTrustLedger {
    /// The real ledger, with the ttl each entry must have.
    pub fn new(inner: Arc<dyn TrustLedger>, ttl: Duration) -> Self {
        Self::with_capacity(inner, ttl, DEFAULT_CAPACITY)
    }

    /// The real ledger with the ttl and the entry bound explicit. A
    /// capacity of zero is raised to one: the cache never holds more than
    /// `capacity` entries, and never fewer than the one being inserted.
    pub fn with_capacity(inner: Arc<dyn TrustLedger>, ttl: Duration, capacity: usize) -> Self {
        Self {
            inner,
            ttl,
            clock: AtomicU64::new(0),
            verify: DEFAULT_VERIFY,
            admitted: RwLock::new(CacheStore::new(capacity)),
            signal: Mutex::new(SignalState {
                checked: None,
                mark: Signal::Silent,
                epoch: 0,
            }),
            lease: SignalLease::new(),
            generation: AtomicU64::new(0),
        }
    }

    /// The ttl the production instance is born with.
    pub fn with_default_ttl(inner: Arc<dyn TrustLedger>) -> Self {
        Self::new(inner, DEFAULT_TTL)
    }

    /// Sets the lease of the watermark check. Called at startup from the
    /// configuration: `Duration::ZERO` is the strict profile (every request
    /// asks the authority).
    pub fn with_verify(mut self, verify_for: Duration) -> Self {
        self.verify = verify_for;
        self
    }

    /// How many grants the cache holds right now (expired ones are swept
    /// first).
    pub fn len(&self) -> usize {
        let mut store = self.write_store();
        store.prune_all_expired(Instant::now());
        store.len()
    }

    /// Whether the cache holds nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Acquires a shared read lock on the store; if poisoned by a panicking
    /// writer, clears the store under the write lock and returns `None` so the
    /// caller falls back to the live ledger (fail closed).
    fn read_store(&self) -> Option<RwLockReadGuard<'_, CacheStore>> {
        match self.admitted.read() {
            Ok(guard) => Some(guard),
            Err(poison) => {
                // Release the read guard carried inside `PoisonError` before
                // upgrading to the write lock to clear the poisoned store.
                drop(poison);
                if let Err(poison) = self.admitted.write() {
                    let mut store = poison.into_inner();
                    store.clear();
                    self.admitted.clear_poison();
                }
                None
            }
        }
    }

    /// Acquires the exclusive write lock on the store, clearing it on poison
    /// so a panicking path can never leave half-written permits behind (fail
    /// closed).
    fn write_store(&self) -> RwLockWriteGuard<'_, CacheStore> {
        match self.admitted.write() {
            Ok(guard) => guard,
            Err(poison) => {
                let mut store = poison.into_inner();
                store.clear();
                self.admitted.clear_poison();
                store
            }
        }
    }

    /// Acquires the watermark signal mutex, resetting fail-closed on poison so
    /// a panicking path can never leave a trusted lease standing.
    fn lock_signal(&self) -> MutexGuard<'_, SignalState> {
        match self.signal.lock() {
            Ok(guard) => guard,
            Err(poison) => {
                let mut state = poison.into_inner();
                state.checked = None;
                state.mark = Signal::Lost;
                state.epoch = state.epoch.wrapping_add(1);
                self.lease.clear();
                self.signal.clear_poison();
                state
            }
        }
    }

    /// The watermark to stamp the next authoritative read with.
    ///
    /// With the lease standing the confirmed mark is reused; with the lease
    /// expired --or `verify` zero-- the authority is asked. A failed probe
    /// is the lost signal: the whole cache is dropped (no old permit is
    /// left to renew), the lease is discarded, and the request is answered
    /// live from the ledger.
    ///
    /// Concurrent probes can finish out of order, so a settlement is only
    /// applied if no other settlement (or write of this node) happened
    /// since the probe began: a probe that read the watermark before a
    /// revocation and finishes after a later probe already settled the
    /// moved mark must NOT roll the mark back, or an entry stamped with the
    /// old mark would match again and be served for another lease. A probe
    /// that lost that race is discarded and the newer state is used only if
    /// its lease still stands (otherwise, including under `verify == 0`, the
    /// probe is repeated).
    async fn consult(&self) -> Signal {
        if let Some(mark) = self.lease.load_if_valid(Instant::now()) {
            return mark;
        }
        loop {
            let started_at_epoch = {
                let state = self.lock_signal();
                if let Some(checked) = state.checked
                    && Instant::now().duration_since(checked) < self.verify
                {
                    return state.mark;
                }
                state.epoch
            };
            let probed = self.inner.revocation_watermark().await;
            if probed.is_err() {
                // The lost signal drops the whole cache, whatever the
                // order of arrival: the closed side never loses to a race.
                self.write_store().clear();
            }
            let mut state = self.lock_signal();
            let lost = probed.is_err();
            if state.epoch != started_at_epoch && !lost {
                // Another settlement or a local write happened while this
                // probe was in flight: its reading may predate them. Reuse
                // the newer settled mark only while its lease is still valid;
                // under `verify == 0` or an expired lease, re-probe.
                if let Some(checked) = state.checked
                    && Instant::now().duration_since(checked) < self.verify
                {
                    return state.mark;
                }
                continue;
            }
            state.epoch = state.epoch.wrapping_add(1);
            let (mark, checked) = match probed {
                Ok(Some(mark)) => (Signal::Current(mark), Some(Instant::now())),
                // A ledger without watermark never will have one: renew
                // the lease so as not to probe on every request.
                Ok(None) => (Signal::Silent, Some(Instant::now())),
                // Lost: the lease is discarded; every request probes again
                // until the signal returns.
                Err(_) => (Signal::Lost, None),
            };
            state.checked = checked;
            state.mark = mark;
            self.lease.publish(checked, self.verify, mark);
            return mark;
        }
    }

    /// Forgets the lease after a write of this node: the write moved the
    /// world the authority describes, so the next request looks again. It
    /// also bumps the epoch so a probe already in flight, which may have
    /// read the watermark before the write, cannot renew the lease.
    fn forget_signal(&self) {
        let mut state = self.lock_signal();
        state.checked = None;
        state.epoch = state.epoch.wrapping_add(1);
        self.lease.clear();
    }

    /// Whether the confirmed mark is still the one the snapshot was stamped
    /// with: if a local write forgot the lease or a concurrent request
    /// re-probed while the ledger answered and the world moved, the snapshot
    /// predates a revocation and is not inserted.
    fn mark_holds(&self, expected: Signal) -> bool {
        let state = self.lock_signal();
        if state.checked.is_none() {
            return false;
        }
        match (state.mark, expected) {
            (Signal::Current(now), Signal::Current(then)) => now == then,
            (Signal::Silent, Signal::Silent) => true,
            _ => false,
        }
    }
}

#[async_trait]
impl TrustLedger for CachedTrustLedger {
    async fn grant_fence(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
    ) -> Result<hodei_catalog::trust::GrantFence, CatalogError> {
        self.inner.grant_fence(account, repository, digest).await
    }

    async fn invalidate_snapshot(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        cause: &str,
        at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let result = self
            .inner
            .invalidate_snapshot(account, repository, digest, cause, at)
            .await;
        let mut store = self.write_store();
        store.remove_by_ref(account, repository, digest);
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        result
    }

    async fn publish_snapshot(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        cause: &str,
        at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let result = self
            .inner
            .publish_snapshot(account, repository, digest, cause, at)
            .await;
        let mut store = self.write_store();
        store.remove_by_ref(account, repository, digest);
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        result
    }

    async fn grant_fenced(
        &self,
        grants: &[TrustGrant],
        fence: &hodei_catalog::trust::GrantFence,
    ) -> Result<(), CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let result = self.inner.grant_fenced(grants, fence).await;
        let mut store = self.write_store();
        for grant in grants {
            store.remove_by_ref(&grant.account, &grant.repository, &grant.digest);
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        result
    }
    async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
        // Bump generation before the ledger write so reads already in flight
        // cannot insert stale snapshots, and again under the store write lock
        // after the ledger commits so reads started mid-write cannot resurrect
        // pre-write state.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.grant(grants).await?;
        // The new grant --or the new decision that re-grants something
        // revoked-- invalidates its key: what the cache held was the
        // answer to an earlier question.
        let mut store = self.write_store();
        for grant in grants {
            store.remove_by_ref(&grant.account, &grant.repository, &grant.digest);
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        Ok(())
    }

    async fn revoke_decision(
        &self,
        account: &str,
        repository: &str,
        decision_id: &str,
        actor: &str,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let revoked = self
            .inner
            .revoke_decision(account, repository, decision_id, actor, reason, at)
            .await?;
        let now = Instant::now();
        let mut store = self.write_store();
        store.retain(now, |key, entry| {
            !(key.account() == account
                && key.repository() == repository
                && entry.grant.decision_id == decision_id)
        });
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        Ok(revoked)
    }

    async fn revoke_decision_for_account(
        &self,
        account: &str,
        decision_id: &str,
        actor: &str,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let revoked = self
            .inner
            .revoke_decision_for_account(account, decision_id, actor, reason, at)
            .await?;
        let now = Instant::now();
        let mut store = self.write_store();
        store.retain(now, |key, entry| {
            !(key.account() == account && entry.grant.decision_id == decision_id)
        });
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        Ok(revoked)
    }

    async fn revoke_digest(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        actor: &str,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let revoked = self
            .inner
            .revoke_digest(account, repository, digest, actor, reason, at)
            .await?;
        let mut store = self.write_store();
        store.remove_by_ref(account, repository, digest);
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.forget_signal();
        Ok(revoked)
    }

    async fn active_grant(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        at: DateTime<Utc>,
    ) -> Result<Option<TrustGrant>, CatalogError> {
        // First the shared authority's signal: free while the lease stands,
        // one cheap read once it expired. A lost signal already dropped the
        // store in `consult`; here it closes the cached path so no cached
        // permit serves while the world cannot be checked.
        let signal = self.consult().await;
        // The cache shortens the trip, not the life of the grant: an entry
        // only serves if the validity of the grant it holds is still
        // standing **at the time asked**, its ttl has not elapsed and the
        // watermark that stamped it is still the world's. Three clocks
        // --validity, ttl, watermark--; if one lies, the most closed wins.
        if !matches!(signal, Signal::Lost) {
            let outcome = self.read_store().map(|store| {
                store.lookup(
                    account,
                    repository,
                    digest,
                    at,
                    signal,
                    Instant::now(),
                    &self.clock,
                )
            });
            match outcome {
                Some(LookupResult::Hit(grant)) => return Ok(Some((*grant).clone())),
                Some(LookupResult::Stale) => {
                    self.write_store().remove_if_stale(
                        account,
                        repository,
                        digest,
                        signal,
                        Instant::now(),
                    );
                }
                Some(LookupResult::Miss) | None => {}
            }
        }
        let gen_before = self.generation.load(Ordering::SeqCst);
        let stamp = match signal {
            Signal::Current(mark) => Some(mark),
            _ => None,
        };
        let grant = self
            .inner
            .active_grant(account, repository, digest, at)
            .await?;
        // Only the **current** affirmation is cached: absence, ledger
        // failure and expired entries are always asked again.
        if let Some(active) = grant.as_ref().filter(|grant| grant.is_active_at(at))
            && !matches!(signal, Signal::Lost)
        {
            // While holding the store: if a write of this node bumped the
            // generation, or the authority moved the watermark while the
            // ledger answered, the snapshot may predate a revocation and is
            // not inserted. It costs at most one extra read of the ledger,
            // never a stale permit.
            let mut store = self.write_store();
            let now = Instant::now();
            if gen_before == self.generation.load(Ordering::SeqCst)
                && self.mark_holds(signal)
                && let Some(expires_at) = now.checked_add(self.ttl)
            {
                let used = self.clock.fetch_add(1, Ordering::Relaxed);
                store.insert(
                    SharedKey::new(account, repository, digest),
                    Entry {
                        grant: Arc::new(active.clone()),
                        expires_at,
                        stamp,
                        used: AtomicU64::new(used),
                    },
                    used,
                    now,
                );
            }
        }
        Ok(grant)
    }

    async fn grants_of(
        &self,
        account: &str,
        repository: &str,
    ) -> Result<Vec<TrustGrant>, CatalogError> {
        self.inner.grants_of(account, repository).await
    }

    /// The book's own mark, unchanged: the wrapper adds no invalidations of
    /// its own that the authority would not know.
    async fn revocation_watermark(&self) -> Result<Option<u64>, CatalogError> {
        self.inner.revocation_watermark().await
    }

    async fn active_digests(
        &self,
        account: &str,
        repository: &str,
        digests: &[ContentDigest],
        at: DateTime<Utc>,
    ) -> Result<Vec<ContentDigest>, CatalogError> {
        // A listing reads the ledger itself: the page is answered by one
        // bounded read of the inner ledger, and a listing does not fill a
        // per-digest cache with the digests it merely names.
        self.inner
            .active_digests(account, repository, digests, at)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// The tests' ledger: it remembers its reads and denies whatever is
    /// put in front of it, with no database behind it.
    struct FakeLedger {
        grants: tokio::sync::Mutex<Vec<TrustGrant>>,
        reads: AtomicUsize,
        /// The watermark the ledger answers: `SILENT` (no signal), `LOST`
        /// (the probe fails) or a confirmed mark.
        mark: std::sync::atomic::AtomicI64,
        /// When armed, the next watermark probe reads its value, announces
        /// it entered (`.0`) and then waits to be released (`.1`) before
        /// answering: a probe that finishes late.
        gate: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    }

    const SILENT: i64 = -1;
    const LOST: i64 = -2;

    impl FakeLedger {
        fn new(grants: Vec<TrustGrant>) -> Self {
            Self {
                grants: tokio::sync::Mutex::new(grants),
                reads: AtomicUsize::new(0),
                mark: std::sync::atomic::AtomicI64::new(SILENT),
                gate: std::sync::Mutex::new(None),
            }
        }

        fn set_mark(&self, mark: i64) {
            self.mark.store(mark, Ordering::SeqCst);
        }

        fn the_reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    fn a_grant(digest: &ContentDigest) -> TrustGrant {
        TrustGrant {
            account: "acme".to_string(),
            repository: "trusted-repo".to_string(),
            digest: digest.clone(),
            decision_id: "dec-1".to_string(),
            actor: "promoter".to_string(),
            granted_at: Utc::now(),
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: Some("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app".to_string()),
            policy_version: Some("1.0.0".to_string()),
            capsule_hash: Some("sha256:capsule".to_string()),
            risk_version: Some(0),
            valid_until: Some(Utc::now() + chrono::Duration::hours(1)),
        }
    }

    #[async_trait]
    impl TrustLedger for FakeLedger {
        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            self.grants.lock().await.extend_from_slice(grants);
            Ok(())
        }

        async fn revoke_decision(
            &self,
            _account: &str,
            _repository: &str,
            decision_id: &str,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut grants = self.grants.lock().await;
            let mut revoked = 0;
            for grant in grants.iter_mut() {
                if grant.decision_id == decision_id && grant.revoked_at.is_none() {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn revoke_decision_for_account(
            &self,
            account: &str,
            decision_id: &str,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut grants = self.grants.lock().await;
            let mut revoked = 0;
            for grant in grants.iter_mut() {
                if grant.account == account
                    && grant.decision_id == decision_id
                    && grant.revoked_at.is_none()
                {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn revoke_digest(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut grants = self.grants.lock().await;
            let mut revoked = 0;
            for grant in grants.iter_mut() {
                if &grant.digest == digest && grant.revoked_at.is_none() {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn active_grant(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            at: DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .grants
                .lock()
                .await
                .iter()
                .find(|grant| &grant.digest == digest && grant.is_active_at(at))
                .cloned())
        }

        async fn grants_of(
            &self,
            _account: &str,
            _repository: &str,
        ) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(self.grants.lock().await.clone())
        }

        async fn revocation_watermark(&self) -> Result<Option<u64>, CatalogError> {
            let value = self.mark.load(Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            match value {
                SILENT => Ok(None),
                LOST => Err(CatalogError::unavailable("the signal is lost")),
                mark => Ok(Some(mark as u64)),
            }
        }
    }

    fn the_digest_of(label: &str) -> ContentDigest {
        ContentDigest::of_bytes(label.as_bytes())
    }

    /// The raison d'etre of the cache: the second request for the same
    /// digest does not go back to the ledger.
    #[tokio::test]
    async fn an_admitted_digest_is_asked_to_the_book_once() {
        let digest = the_digest_of("admitted bytes");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60));

        for _ in 0..3 {
            let grant = cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("la cache responde");
            assert!(grant.expect("hay concesion").is_active_at(Utc::now()));
        }
        assert_eq!(fake.the_reads(), 1, "dos de tres lecturas fueron por cache");
    }

    /// Security AC: a revocation by this instance is noticed on the
    /// next request, without waiting for the ttl.
    #[tokio::test]
    async fn a_revocation_takes_effect_on_the_next_request() {
        let digest = the_digest_of("revoked bytes");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60));

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("la primera concede")
                .is_some()
        );

        cached
            .revoke_digest(
                "acme",
                "trusted-repo",
                &digest,
                "gatekeeper",
                "CVE-2026-0001",
                Utc::now(),
            )
            .await
            .expect("la revocacion pasa por la cache");

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("la segunda pregunta")
                .is_none(),
            "revocado, la cache no lo recuerda"
        );
    }

    /// Revocation by decision sweeps all its keys: the decision
    /// promoted several digests at once.
    #[tokio::test]
    async fn revoking_a_decision_clears_every_digest_it_granted() {
        let first = the_digest_of("first");
        let second = the_digest_of("second");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&first), a_grant(&second)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60));

        for digest in [&first, &second] {
            cached
                .active_grant("acme", "trusted-repo", digest, Utc::now())
                .await
                .expect("ambos concedidos");
        }
        cached
            .revoke_decision(
                "acme",
                "trusted-repo",
                "dec-1",
                "gatekeeper",
                "policy",
                Utc::now(),
            )
            .await
            .expect("revocar la decision");

        for digest in [&first, &second] {
            assert!(
                cached
                    .active_grant("acme", "trusted-repo", digest, Utc::now())
                    .await
                    .expect("la cache vuelve al libro")
                    .is_none()
            );
        }
    }

    /// AC1: the key is the digest. Moving the tag to other bytes
    /// asks for a key the cache does not have: yesterday's decision
    /// about `sha256:X` says nothing about `sha256:Y`.
    #[tokio::test]
    async fn a_moved_tag_does_not_inherit_the_cached_decision() {
        let old_bytes = the_digest_of("the bytes the tag had");
        let new_bytes = the_digest_of("the bytes the tag moved to");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&old_bytes)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60));

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &old_bytes, Utc::now())
                .await
                .expect("lo viejo esta concedido")
                .is_some()
        );

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &new_bytes, Utc::now())
                .await
                .expect("lo nuevo se pregunta al libro")
                .is_none(),
            "la cache no presta su si a otros bytes"
        );
    }

    /// What is denied is asked every time: promoting something new from another
    /// instance is served on the next request.
    #[tokio::test]
    async fn negatives_are_never_cached() {
        let digest = the_digest_of("not yet admitted");
        let fake = std::sync::Arc::new(FakeLedger::new(Vec::new()));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60));

        for _ in 0..2 {
            assert!(
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
                    .expect("el libro dice que no")
                    .is_none()
            );
        }
        assert_eq!(fake.the_reads(), 2, "cada no vuelve a preguntar");

        // And when another instance promotes, it shows up here with no ttl in between.
        fake.grant(&[a_grant(&digest)])
            .await
            .expect("promocion ajena");
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("la promocion se sirve")
                .is_some()
        );
    }

    /// The ttl is the staleness ceiling: once the entry expires, the
    /// cache asks again, and if the ledger died in the meantime, the
    /// question is made and fails --a failure is never a permit.
    #[tokio::test]
    async fn an_expired_entry_asks_the_book_again() {
        let digest = the_digest_of("expired admission");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::ZERO);

        for _ in 0..2 {
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("con ttl cero nada es fresco");
        }
        assert_eq!(fake.the_reads(), 2, "el ttl expirado iguala al libro vivo");
    }

    /// The ledger that lets itself be blocked inside the read, to pin the
    /// race between a read started before the revocation and its
    /// later insertion.
    struct BlockyLedger {
        grants: tokio::sync::Mutex<Vec<TrustGrant>>,
        entered: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl BlockyLedger {
        fn new(grants: Vec<TrustGrant>) -> Self {
            Self {
                grants: tokio::sync::Mutex::new(grants),
                entered: tokio::sync::Mutex::new(None),
                release: tokio::sync::Mutex::new(None),
            }
        }

        /// Arms a barrier: the next read signals and waits.
        async fn arm(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *self.entered.lock().await = Some(entered_tx);
            *self.release.lock().await = Some(release_rx);
            (entered_rx, release_tx)
        }
    }

    #[async_trait]
    impl TrustLedger for BlockyLedger {
        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            *self.grants.lock().await = grants.to_vec();
            Ok(())
        }

        async fn revoke_decision(
            &self,
            account: &str,
            _repository: &str,
            decision_id: &str,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut revoked = 0;
            for grant in self.grants.lock().await.iter_mut() {
                if grant.account == account
                    && grant.decision_id == decision_id
                    && grant.revoked_at.is_none()
                {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn revoke_decision_for_account(
            &self,
            account: &str,
            decision_id: &str,
            actor: &str,
            reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            self.revoke_decision(account, "trusted-repo", decision_id, actor, reason, at)
                .await
        }

        async fn revoke_digest(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut revoked = 0;
            for grant in self.grants.lock().await.iter_mut() {
                if &grant.digest == digest && grant.revoked_at.is_none() {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn active_grant(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            at: DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            // The snapshot is taken **before** the barrier: a ledger read
            // started before the revocation sees the state there was
            // when it began, and the problem is where the caching wrapper
            // inserts that late snapshot.
            let snapshot = {
                let grants = self.grants.lock().await;
                grants
                    .iter()
                    .find(|grant| &grant.digest == digest && grant.is_active_at(at))
                    .cloned()
            };
            if let Some(sender) = self.entered.lock().await.take() {
                let _ = sender.send(());
                if let Some(waiter) = self.release.lock().await.take() {
                    let _ = waiter.await;
                }
            }
            Ok(snapshot)
        }

        async fn grants_of(
            &self,
            _account: &str,
            _repo: &str,
        ) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(self.grants.lock().await.clone())
        }
    }

    /// AC1: the race reproduced with deterministic barriers. A
    /// read started **before** the revocation cannot reopen the
    /// grant in the cache after its confirmation.
    #[tokio::test]
    async fn a_read_started_before_a_confirmed_revoke_never_admits_again() {
        let digest = the_digest_of("revoked mid-read");
        let book = std::sync::Arc::new(BlockyLedger::new(vec![a_grant(&digest)]));
        let cached = std::sync::Arc::new(CachedTrustLedger::new(
            book.clone(),
            Duration::from_secs(60),
        ));

        let (entered, release) = book.arm().await;
        let reader = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        entered.await.expect("the read reached the book");

        cached
            .revoke_digest(
                "acme",
                "trusted-repo",
                &digest,
                "gatekeeper",
                "CVE-2026-0001",
                Utc::now(),
            )
            .await
            .expect("the revoke is confirmed while the read is in flight");
        release.send(()).expect("the blocked read is released");

        let in_flight = reader.await.expect("the reader task finished");
        assert!(
            in_flight.expect("the in-flight read answered").is_some(),
            "la peticion en vuelo se atiende con su snapshot"
        );

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("the next query goes to the book")
                .is_none(),
            "AC1: ninguna consulta iniciada tras la confirmacion reabre la concesion vieja"
        );
    }

    /// The same race with a re-grant: a new grant written
    /// during the old read cannot be masked by the late insertion
    /// of the earlier decision.
    #[tokio::test]
    async fn a_regrant_written_mid_read_is_not_buried_by_the_stale_insert() {
        let digest = the_digest_of("regranted mid-read");
        let book = std::sync::Arc::new(BlockyLedger::new(vec![a_grant(&digest)]));
        let cached = std::sync::Arc::new(CachedTrustLedger::new(
            book.clone(),
            Duration::from_secs(60),
        ));

        let (entered, release) = book.arm().await;
        let reader = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        entered.await.expect("the read reached the book");

        let mut fresh = a_grant(&digest);
        fresh.decision_id = "dec-2".to_string();
        cached
            .grant(&[fresh])
            .await
            .expect("the regrant lands mid-read");
        release.send(()).expect("the blocked read is released");
        reader
            .await
            .expect("the reader task finished")
            .expect("the in-flight read answered");

        let found = cached
            .active_grant("acme", "trusted-repo", &digest, Utc::now())
            .await
            .expect("the ledger answers");
        assert_eq!(
            found.expect("the fresh grant admits").decision_id,
            "dec-2",
            "la decision nueva no queda enterrada por la insercion vieja"
        );
    }

    /// AC3: the revocation of an account does not tear down the entries nor the
    /// progress of in-flight reads of another account.
    #[tokio::test]
    async fn revoking_one_account_leaves_another_in_flight_untouched() {
        let mine = a_grant(&the_digest_of("mine"));
        let mut theirs = a_grant(&the_digest_of("theirs"));
        theirs.account = "globex".to_string();
        let book = std::sync::Arc::new(BlockyLedger::new(vec![mine, theirs.clone()]));
        let cached = std::sync::Arc::new(CachedTrustLedger::new(
            book.clone(),
            Duration::from_secs(60),
        ));

        let (entered, release) = book.arm().await;
        let theirs_digest = theirs.digest.clone();
        let reader = {
            let cached = cached.clone();
            let theirs_digest = theirs_digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("globex", "trusted-repo", &theirs_digest, Utc::now())
                    .await
            })
        };
        entered.await.expect("the globex read is in flight");

        cached
            .revoke_decision(
                "acme",
                "trusted-repo",
                "dec-1",
                "gatekeeper",
                "policy",
                Utc::now(),
            )
            .await
            .expect("the acme revoke is confirmed");
        release.send(()).expect("the globex read is released");
        let _ = reader.await.expect("the reader task finished");

        assert!(
            cached
                .active_grant("globex", "trusted-repo", &theirs_digest, Utc::now())
                .await
                .expect("globex still admitted")
                .is_some(),
            "AC3: revocar en acme no invalida a globex"
        );
    }

    /// AC2, and the separation the contract requires: the cache shortens the
    /// trip, it does not lengthen the life. An entry with a one-hour ttl does not
    /// serve a grant whose validity expired.
    #[tokio::test]
    async fn the_cache_does_not_extend_the_validity_of_a_grant() {
        let digest = the_digest_of("short lived admission");
        let mut grant = a_grant(&digest);
        grant.valid_until = Some(Utc::now() + chrono::Duration::minutes(5));
        let fake = std::sync::Arc::new(FakeLedger::new(vec![grant]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(3600));

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("viva, se sirve")
                .is_some()
        );

        let later = Utc::now() + chrono::Duration::hours(1);
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, later)
                .await
                .expect("caducada, el libro lo dice")
                .is_none(),
            "la cache no presta vida a un grant caducado"
        );
        assert_eq!(fake.the_reads(), 2, "y la caducidad se comprueba de nuevo");
    }

    /// HSP-320: a revocation confirmed behind this cache's back (another
    /// node) moves the watermark; the stamped entry falls on the next
    /// request instead of waiting for the ttl.
    #[tokio::test]
    async fn a_foreign_revocation_drops_the_entry_when_the_watermark_moves() {
        let digest = the_digest_of("foreign revocation");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        fake.set_mark(7);
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60))
            .with_verify(Duration::ZERO);

        for _ in 0..2 {
            assert!(
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
                    .expect("served")
                    .is_some()
            );
        }
        assert_eq!(fake.the_reads(), 1, "the second request was a cache hit");

        // Another node revokes: the ledger changes and the mark moves.
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revocation");
        fake.set_mark(8);

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("answers")
                .is_none(),
            "the revoked trust is not honored after the watermark moved"
        );
    }

    /// HSP-320: within the lease the cache does not probe; past it, it does.
    /// The lease is the bound of the exposure.
    #[tokio::test]
    async fn the_lease_bounds_the_exposure_to_a_foreign_revocation() {
        let digest = the_digest_of("lease");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        fake.set_mark(1);
        let lease = Duration::from_millis(200);
        let cached =
            CachedTrustLedger::new(fake.clone(), Duration::from_secs(60)).with_verify(lease);

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("served")
                .is_some()
        );
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revocation");
        fake.set_mark(2);

        tokio::time::sleep(lease + Duration::from_millis(50)).await;
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("answers")
                .is_none(),
            "past the lease the foreign revocation is honored"
        );
    }

    /// HSP-320 hard rule: a lost signal never renews a cached ALLOW. The
    /// cache is dropped and the request goes to the ledger; if the ledger
    /// also fails, the answer is an error, never a permit.
    #[tokio::test]
    async fn a_lost_signal_never_renews_a_cached_allow() {
        let digest = the_digest_of("lost signal");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        fake.set_mark(1);
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60))
            .with_verify(Duration::ZERO);
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("served")
                .is_some()
        );
        assert_eq!(fake.the_reads(), 1);

        fake.set_mark(LOST);
        // The signal is lost: the entry is NOT served from the cache; the
        // request reads the live ledger (a second read), which still holds.
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("the live ledger answers")
                .is_some()
        );
        assert_eq!(
            fake.the_reads(),
            2,
            "no cached permit served on a lost signal"
        );

        // And the snapshot of the lost-signal read was not inserted: once
        // the signal returns, with a moved world, nothing stale survives.
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revocation");
        fake.set_mark(2);
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("answers")
                .is_none()
        );
    }

    /// A ledger without signal keeps the plain ttl semantics.
    #[tokio::test]
    async fn a_silent_ledger_keeps_the_plain_ttl_semantics() {
        let digest = the_digest_of("silent");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::from_secs(60))
            .with_verify(Duration::ZERO);
        for _ in 0..3 {
            assert!(
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
                    .expect("served")
                    .is_some()
            );
        }
        assert_eq!(fake.the_reads(), 1, "the ttl rules without a signal");
    }

    /// HSP-320 review: probes that finish out of order must not roll the
    /// mark back. P1 reads mark 1 before the revocation and answers late;
    /// P2 (later) settles mark 2. If P1's stale settlement were applied,
    /// the entry stamped 1 would match again and the revoked trust would be
    /// served for another lease.
    #[tokio::test]
    async fn a_late_probe_does_not_roll_the_mark_back() {
        use tokio::sync::Notify;
        let digest = the_digest_of("late probe");
        let fake = std::sync::Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        fake.set_mark(1);
        let lease = Duration::from_millis(200);
        let cached = std::sync::Arc::new(
            CachedTrustLedger::new(fake.clone(), Duration::from_secs(60)).with_verify(lease),
        );
        // The entry, stamped with mark 1.
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("served")
                .is_some()
        );
        tokio::time::sleep(lease + Duration::from_millis(50)).await;

        // P1: the lease expired, so it probes; it reads mark 1 and stalls.
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *fake.gate.lock().unwrap() = Some((entered.clone(), release.clone()));
        let p1 = {
            let (cached, digest) = (cached.clone(), digest.clone());
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        entered.notified().await;

        // The foreign revocation is confirmed; a later probe P2 settles 2.
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revocation");
        fake.set_mark(2);
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("P2 answers")
                .is_none()
        );

        // P1 finally answers with its stale reading.
        release.notify_one();
        let _ = p1.await.expect("P1 finishes");

        // Lease standing: the stale mark 1 must not have been restored.
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("answers")
                .is_none(),
            "the revoked trust was served after a late probe rolled the mark back"
        );
    }

    // ---- HSP-330: bounded cache with deterministic eviction ----

    fn grants_for(labels: &[String]) -> Vec<TrustGrant> {
        labels
            .iter()
            .map(|label| a_grant(&the_digest_of(label)))
            .collect()
    }

    async fn ask(cached: &CachedTrustLedger, label: &str) -> bool {
        cached
            .active_grant("acme", "trusted-repo", &the_digest_of(label), Utc::now())
            .await
            .expect("the ledger answers")
            .is_some()
    }

    /// With N+1 distinct keys the cache never exceeds N, and the evicted
    /// key (the least recently used) is re-read from the live ledger.
    #[tokio::test]
    async fn n_plus_one_keys_never_exceed_the_bound_and_the_victim_is_reread() {
        let labels: Vec<String> = (0..4).map(|i| format!("k{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        let cached = CachedTrustLedger::with_capacity(fake.clone(), Duration::from_secs(60), 3);
        for label in &labels {
            assert!(ask(&cached, label).await);
            assert!(cached.len() <= 3, "the bound holds after every insertion");
        }
        assert_eq!(cached.len(), 3);
        assert_eq!(fake.the_reads(), 4);

        // k0 was the least recently used: it was evicted and is re-read.
        assert!(ask(&cached, "k0").await);
        assert_eq!(
            fake.the_reads(),
            5,
            "the evicted key goes to the live ledger"
        );
        // k3 (most recent before that) is still cached: no read.
        assert!(ask(&cached, "k3").await);
        assert_eq!(fake.the_reads(), 5, "a surviving key is a cache hit");
    }

    /// A hit refreshes recency: the key just used survives, the one
    /// untouched for longest is the victim.
    #[tokio::test]
    async fn a_hit_protects_its_entry_from_eviction() {
        let labels: Vec<String> = (0..3).map(|i| format!("r{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        let cached = CachedTrustLedger::with_capacity(fake.clone(), Duration::from_secs(60), 2);
        ask(&cached, "r0").await;
        ask(&cached, "r1").await;
        ask(&cached, "r0").await; // r0 is now more recent than r1
        ask(&cached, "r2").await; // evicts r1, not r0
        let reads = fake.the_reads();
        ask(&cached, "r0").await;
        assert_eq!(fake.the_reads(), reads, "r0 survived thanks to its hit");
        ask(&cached, "r1").await;
        assert_eq!(fake.the_reads(), reads + 1, "r1 was the victim");
    }

    /// Replaying the same sequence evicts the same keys, and the cache
    /// matches a reference LRU model after every step (sweep over
    /// capacities and a pseudo-random but fixed access pattern).
    #[tokio::test]
    async fn eviction_is_deterministic_and_matches_the_lru_model() {
        let labels: Vec<String> = (0..9).map(|i| format!("m{i}")).collect();
        for capacity in 1..=6usize {
            let mut traces: Vec<Vec<usize>> = Vec::new();
            for _run in 0..2 {
                let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
                let cached = CachedTrustLedger::with_capacity(
                    fake.clone(),
                    Duration::from_secs(60),
                    capacity,
                );
                // Reference model: most recent last.
                let mut model: Vec<usize> = Vec::new();
                let mut trace = Vec::new();
                let mut seed: u64 = 0x9E37_79B9_7F4A_7C15 ^ capacity as u64;
                for _ in 0..200 {
                    seed = seed
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let pick = ((seed >> 33) as usize) % labels.len();
                    let reads = fake.the_reads();
                    assert!(ask(&cached, &labels[pick]).await);
                    let hit = fake.the_reads() == reads;
                    assert_eq!(hit, model.contains(&pick), "hit/miss follows the model");
                    model.retain(|k| *k != pick);
                    model.push(pick);
                    if model.len() > capacity {
                        model.remove(0);
                    }
                    assert!(cached.len() <= capacity, "never above the bound");
                    assert_eq!(cached.len(), model.len());
                    cached.admitted.read().unwrap().assert_invariants();
                    trace.push(usize::from(hit));
                }
                traces.push(trace);
            }
            assert_eq!(
                traces[0], traces[1],
                "the same sequence evicts the same keys"
            );
        }
    }

    /// Eviction must never fail open on a revocation: an evicted key that
    /// was revoked meanwhile is denied on re-read, and a surviving key is
    /// invalidated by the watermark as before.
    #[tokio::test]
    async fn eviction_never_serves_a_revoked_trust() {
        let labels: Vec<String> = (0..3).map(|i| format!("v{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        fake.set_mark(1);
        let cached = CachedTrustLedger::with_capacity(fake.clone(), Duration::from_secs(60), 2)
            .with_verify(Duration::ZERO);
        ask(&cached, "v0").await;
        ask(&cached, "v1").await;
        ask(&cached, "v2").await; // evicts v0
        // A foreign node revokes v0 (evicted) and v2 (cached).
        for label in ["v0", "v2"] {
            fake.revoke_digest(
                "acme",
                "trusted-repo",
                &the_digest_of(label),
                "other",
                "cve",
                Utc::now(),
            )
            .await
            .expect("foreign revocation");
        }
        fake.set_mark(2);
        assert!(
            !ask(&cached, "v0").await,
            "the evicted key is re-read: revoked"
        );
        assert!(
            !ask(&cached, "v2").await,
            "the cached key falls by the watermark"
        );
        assert!(
            ask(&cached, "v1").await,
            "the untouched grant is still served"
        );
    }

    /// Zero is raised to one: the cache stays usable and bounded.
    #[tokio::test]
    async fn a_zero_capacity_is_raised_to_one() {
        let labels: Vec<String> = (0..2).map(|i| format!("z{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        let cached = CachedTrustLedger::with_capacity(fake, Duration::from_secs(60), 0);
        ask(&cached, "z0").await;
        ask(&cached, "z1").await;
        assert_eq!(cached.len(), 1);
    }

    /// Lazy expiration on a non-zero TTL: an entry serves while fresh, then
    /// once `expires_at <= now` it is treated as a miss, removed from the
    /// store and re-read from the live ledger (denying if revoked meanwhile).
    #[tokio::test]
    async fn lazy_expiration_removes_expired_entry_and_never_serves_stale() {
        let digest = the_digest_of("short-ttl-lazy");
        let fake = Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let ttl = Duration::from_millis(40);
        let cached = CachedTrustLedger::new(fake.clone(), ttl);

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("initial read")
                .is_some()
        );
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("cached hit before ttl")
                .is_some()
        );
        assert_eq!(fake.the_reads(), 1, "second read within ttl hits cache");

        // Revoke behind the cache's back (silent ledger: TTL is the ceiling).
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revoke");
        tokio::time::sleep(ttl + Duration::from_millis(25)).await;

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("read past ttl goes live")
                .is_none(),
            "expired entry must never be served"
        );
        assert_eq!(fake.the_reads(), 2, "expired entry triggered live read");
        let store = cached.admitted.read().unwrap();
        assert_eq!(store.len(), 0, "expired entry was removed on lookup");
        store.assert_invariants();
    }

    /// Deterministic store test: bounded expiration pruning on insert removes
    /// an expired MRU entry before considering a still-live LRU entry for
    /// eviction, and respects the per-insert prune budget on bursts.
    #[test]
    fn bounded_pruning_reclaims_expired_entries_before_evicting_live_lru() {
        let clock = AtomicU64::new(0);
        let mut store = CacheStore::new(2);
        let base = Instant::now();
        let ttl = Duration::from_secs(60);
        let at = Utc::now();

        let d0 = the_digest_of("exp-k0");
        let d1 = the_digest_of("exp-k1");
        let d2 = the_digest_of("exp-k2");

        // Insert k0 at t=0, k1 at t=30s.
        let u0 = clock.fetch_add(1, Ordering::Relaxed);
        store.insert(
            SharedKey::new("acme", "trusted-repo", &d0),
            Entry {
                grant: Arc::new(a_grant(&d0)),
                expires_at: base + ttl,
                stamp: None,
                used: AtomicU64::new(u0),
            },
            u0,
            base,
        );
        let t1 = base + Duration::from_secs(30);
        let u1 = clock.fetch_add(1, Ordering::Relaxed);
        store.insert(
            SharedKey::new("acme", "trusted-repo", &d1),
            Entry {
                grant: Arc::new(a_grant(&d1)),
                expires_at: t1 + ttl,
                stamp: None,
                used: AtomicU64::new(u1),
            },
            u1,
            t1,
        );

        // Touch k0 at t=40s so k0 is MRU and k1 is LRU, even though k0 expires
        // earlier than k1 (hits never extend TTL).
        let t_hit = base + Duration::from_secs(40);
        assert!(matches!(
            store.lookup(
                "acme",
                "trusted-repo",
                &d0,
                at,
                Signal::Silent,
                t_hit,
                &clock
            ),
            LookupResult::Hit(_)
        ));

        // At t=65s, k0 is expired (60 <= 65) while k1 is still live (90 > 65).
        // Inserting k2 must prune expired k0 and preserve live LRU k1.
        let t2 = base + Duration::from_secs(65);
        let u2 = clock.fetch_add(1, Ordering::Relaxed);
        store.insert(
            SharedKey::new("acme", "trusted-repo", &d2),
            Entry {
                grant: Arc::new(a_grant(&d2)),
                expires_at: t2 + ttl,
                stamp: None,
                used: AtomicU64::new(u2),
            },
            u2,
            t2,
        );
        store.assert_invariants();
        assert_eq!(store.len(), 2);
        assert!(
            matches!(
                store.lookup("acme", "trusted-repo", &d0, at, Signal::Silent, t2, &clock),
                LookupResult::Miss
            ),
            "expired k0 was pruned"
        );
        assert!(
            matches!(
                store.lookup("acme", "trusted-repo", &d1, at, Signal::Silent, t2, &clock),
                LookupResult::Hit(_)
            ),
            "live k1 was preserved instead of being evicted"
        );
        assert!(
            matches!(
                store.lookup("acme", "trusted-repo", &d2, at, Signal::Silent, t2, &clock),
                LookupResult::Hit(_)
            ),
            "newly inserted k2 is present"
        );
    }

    /// Inserting into a store full of simultaneously expired entries drains up
    /// to `PRUNE_BUDGET_PER_INSERT` per insert and never exceeds `capacity`;
    /// `prune_all_expired` cleans the remainder cleanly.
    #[test]
    fn burst_expiration_prunes_in_bounded_steps_and_never_exceeds_capacity() {
        let clock = AtomicU64::new(0);
        let cap = PRUNE_BUDGET_PER_INSERT * 4;
        let mut store = CacheStore::new(cap);
        let base = Instant::now();
        let ttl = Duration::from_secs(10);

        for i in 0..cap {
            let d = the_digest_of(&format!("burst-old-{i}"));
            let u = clock.fetch_add(1, Ordering::Relaxed);
            store.insert(
                SharedKey::new("acme", "trusted-repo", &d),
                Entry {
                    grant: Arc::new(a_grant(&d)),
                    expires_at: base + ttl,
                    stamp: None,
                    used: AtomicU64::new(u),
                },
                u,
                base,
            );
        }
        assert_eq!(store.len(), cap);

        // Past TTL, one insert prunes PRUNE_BUDGET_PER_INSERT expired entries
        // and inserts the fresh key, staying strictly within capacity.
        let after = base + ttl + Duration::from_secs(1);
        let fresh = the_digest_of("burst-fresh");
        let u = clock.fetch_add(1, Ordering::Relaxed);
        store.insert(
            SharedKey::new("acme", "trusted-repo", &fresh),
            Entry {
                grant: Arc::new(a_grant(&fresh)),
                expires_at: after + ttl,
                stamp: None,
                used: AtomicU64::new(u),
            },
            u,
            after,
        );
        assert_eq!(store.len(), cap - PRUNE_BUDGET_PER_INSERT + 1);
        store.assert_invariants();

        // Sweeping all expired leaves only the fresh key.
        store.prune_all_expired(after);
        assert_eq!(store.len(), 1);
        store.assert_invariants();
    }

    /// Repeated insert/revoke churn compacts stale heap entries so auxiliary
    /// memory stays strictly bounded to O(capacity).
    #[tokio::test]
    async fn heavy_revoke_churn_keeps_heap_and_arena_bounded() {
        let labels: Vec<String> = (0..120).map(|i| format!("churn-{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        let cached = CachedTrustLedger::with_capacity(fake.clone(), Duration::from_secs(60), 4);

        for label in &labels {
            let digest = the_digest_of(label);
            assert!(ask(&cached, label).await);
            cached
                .revoke_digest("acme", "trusted-repo", &digest, "admin", "test", Utc::now())
                .await
                .expect("revoke succeeds");
        }
        let store = cached.admitted.read().unwrap();
        assert_eq!(store.len(), 0);
        store.assert_invariants();
    }

    /// Fail-closed recovery: if a panic poisons the store lock, the cache is
    /// cleared and the next request reads the live ledger rather than trusting
    /// potentially half-written state.
    #[tokio::test]
    async fn poisoned_store_lock_fails_closed_and_recovers_cleanly() {
        let digest = the_digest_of("poisoned-entry");
        let fake = Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = Arc::new(CachedTrustLedger::new(
            fake.clone(),
            Duration::from_secs(60),
        ));

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("initial populate")
                .is_some()
        );
        assert_eq!(fake.the_reads(), 1);

        // Poison the RwLock by panicking while holding the write guard.
        let poisoned = cached.clone();
        let join = std::thread::spawn(move || {
            let _guard = poisoned.admitted.write().unwrap();
            panic!("simulated panic holding cache write lock");
        });
        assert!(join.join().is_err());

        // Revoke behind the cache's back before recovery: poisoned cache must
        // drop its stale permit and read live.
        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("revoke");
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("recovers fail-closed")
                .is_none(),
            "poisoned cache must not serve pre-panic cached entry"
        );
        assert_eq!(fake.the_reads(), 2, "poison recovery went to live ledger");

        // Cache remains usable after recovery.
        let fresh = the_digest_of("after-poison");
        fake.grant(&[a_grant(&fresh)]).await.expect("grant fresh");
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &fresh, Utc::now())
                .await
                .expect("post-recovery read 1")
                .is_some()
        );
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &fresh, Utc::now())
                .await
                .expect("post-recovery read 2")
                .is_some()
        );
        assert_eq!(fake.the_reads(), 3, "recovered cache serves hits again");
        cached.admitted.read().unwrap().assert_invariants();
    }

    /// Concurrent readers combined with revocations and watermark movement
    /// preserve all store invariants and never resurrect a revoked grant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reads_and_revocations_preserve_invariants() {
        let labels: Vec<String> = (0..64).map(|i| format!("conc-{i}")).collect();
        let fake = Arc::new(FakeLedger::new(grants_for(&labels)));
        fake.set_mark(1);
        let cached = Arc::new(
            CachedTrustLedger::with_capacity(fake.clone(), Duration::from_secs(60), 16)
                .with_verify(Duration::from_millis(5)),
        );

        let mut tasks = Vec::new();
        for worker in 0..8usize {
            let cached = cached.clone();
            let labels = labels.clone();
            tasks.push(tokio::spawn(async move {
                let mut seed = 0x517C_C1B7_2722_0A95u64 ^ (worker as u64);
                for _ in 0..250 {
                    seed = seed
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let idx = ((seed >> 33) as usize) % labels.len();
                    let _ = cached
                        .active_grant(
                            "acme",
                            "trusted-repo",
                            &the_digest_of(&labels[idx]),
                            Utc::now(),
                        )
                        .await
                        .expect("concurrent read succeeds");
                }
            }));
        }

        // Revoke half the digests while readers are running.
        for label in &labels[..32] {
            cached
                .revoke_digest(
                    "acme",
                    "trusted-repo",
                    &the_digest_of(label),
                    "gatekeeper",
                    "cve",
                    Utc::now(),
                )
                .await
                .expect("concurrent revoke");
            fake.set_mark(2);
        }

        for task in tasks {
            task.await.expect("reader finishes cleanly");
        }

        // Wait past the short lease and confirm none of the revoked grants are served.
        tokio::time::sleep(Duration::from_millis(15)).await;
        for label in &labels[..32] {
            assert!(
                !ask(&cached, label).await,
                "revoked digest {label} must stay denied"
            );
        }
        assert!(cached.len() <= 16);
        cached.admitted.read().unwrap().assert_invariants();
    }

    /// Ledger with independent barriers for an in-flight `revoke_digest` and
    /// an in-flight `active_grant` started after the revoke's first generation
    /// bump but before the ledger commits the revocation.
    struct MidWriteRaceLedger {
        grants: tokio::sync::Mutex<Vec<TrustGrant>>,
        revoke_entered: Arc<tokio::sync::Notify>,
        revoke_release: Arc<tokio::sync::Notify>,
        read_entered: Arc<tokio::sync::Notify>,
        read_release: Arc<tokio::sync::Notify>,
        arm_read: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl TrustLedger for MidWriteRaceLedger {
        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            self.grants.lock().await.extend_from_slice(grants);
            Ok(())
        }

        async fn revoke_decision(
            &self,
            _account: &str,
            _repository: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_decision_for_account(
            &self,
            _account: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_digest(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            self.revoke_entered.notify_one();
            self.revoke_release.notified().await;
            let mut grants = self.grants.lock().await;
            let mut revoked = 0;
            for grant in grants.iter_mut() {
                if &grant.digest == digest && grant.revoked_at.is_none() {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn active_grant(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            at: DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            let snapshot = {
                let grants = self.grants.lock().await;
                grants
                    .iter()
                    .find(|grant| &grant.digest == digest && grant.is_active_at(at))
                    .cloned()
            };
            if self.arm_read.swap(false, Ordering::SeqCst) {
                self.read_entered.notify_one();
                self.read_release.notified().await;
            }
            Ok(snapshot)
        }

        async fn grants_of(
            &self,
            _account: &str,
            _repository: &str,
        ) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(self.grants.lock().await.clone())
        }
    }

    /// Regression test for mid-write resurrection: a reader that starts AFTER
    /// `revoke_digest`'s pre-write generation bump and reads the still-active
    /// grant before the ledger commits must NEVER cache that revoked grant
    /// once `revoke_digest` completes.
    #[tokio::test]
    async fn a_read_started_mid_revoke_never_resurrects_the_revoked_grant() {
        use tokio::sync::Notify;

        let digest = the_digest_of("mid-write-resurrection");
        let revoke_entered = Arc::new(Notify::new());
        let revoke_release = Arc::new(Notify::new());
        let read_entered = Arc::new(Notify::new());
        let read_release = Arc::new(Notify::new());
        let ledger = Arc::new(MidWriteRaceLedger {
            grants: tokio::sync::Mutex::new(vec![a_grant(&digest)]),
            revoke_entered: revoke_entered.clone(),
            revoke_release: revoke_release.clone(),
            read_entered: read_entered.clone(),
            read_release: read_release.clone(),
            arm_read: std::sync::atomic::AtomicBool::new(true),
        });
        let cached = Arc::new(CachedTrustLedger::new(
            ledger.clone(),
            Duration::from_secs(60),
        ));

        // 1. Start revoke_digest: it bumps generation (0 -> 1) and pauses
        //    inside `inner.revoke_digest` before committing.
        let revoker = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .revoke_digest(
                        "acme",
                        "trusted-repo",
                        &digest,
                        "gatekeeper",
                        "cve",
                        Utc::now(),
                    )
                    .await
            })
        };
        revoke_entered.notified().await;

        // 2. Start reader while revoke is in flight: it sees gen_before == 1,
        //    reads the still-active snapshot from the ledger and pauses.
        let reader = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        read_entered.notified().await;

        // 3. Let revoke commit, invalidate the (empty) store, bump generation
        //    again under `write_store()` (1 -> 2), forget signal, and return.
        revoke_release.notify_one();
        assert_eq!(
            revoker
                .await
                .expect("revoker task finishes")
                .expect("revoke succeeds"),
            1
        );

        // 4. Release the mid-write reader: its in-flight call answers with its
        //    pre-revocation snapshot, but it must NOT insert into the cache.
        read_release.notify_one();
        assert!(
            reader
                .await
                .expect("reader task finishes")
                .expect("in-flight read succeeds")
                .is_some()
        );
        assert_eq!(
            cached.len(),
            0,
            "mid-revoke snapshot must not be cached after revoke committed"
        );
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("post-revoke read succeeds")
                .is_none(),
            "revoked grant must never be resurrected from cache"
        );
    }

    struct ScriptedProbe {
        entered: Option<Arc<tokio::sync::Notify>>,
        release: Option<Arc<tokio::sync::Notify>>,
        result: Result<Option<u64>, CatalogError>,
    }

    struct ScriptedWatermarkLedger {
        grants: tokio::sync::Mutex<Vec<TrustGrant>>,
        probes: std::sync::Mutex<std::collections::VecDeque<ScriptedProbe>>,
        probe_count: AtomicUsize,
    }

    #[async_trait]
    impl TrustLedger for ScriptedWatermarkLedger {
        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            self.grants.lock().await.extend_from_slice(grants);
            Ok(())
        }

        async fn revoke_decision(
            &self,
            _account: &str,
            _repository: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_decision_for_account(
            &self,
            _account: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_digest(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            _actor: &str,
            _reason: &str,
            at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            let mut grants = self.grants.lock().await;
            let mut revoked = 0;
            for grant in grants.iter_mut() {
                if &grant.digest == digest && grant.revoked_at.is_none() {
                    grant.revoked_at = Some(at);
                    revoked += 1;
                }
            }
            Ok(revoked)
        }

        async fn active_grant(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            at: DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            Ok(self
                .grants
                .lock()
                .await
                .iter()
                .find(|grant| &grant.digest == digest && grant.is_active_at(at))
                .cloned())
        }

        async fn grants_of(
            &self,
            _account: &str,
            _repository: &str,
        ) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(self.grants.lock().await.clone())
        }

        async fn revocation_watermark(&self) -> Result<Option<u64>, CatalogError> {
            self.probe_count.fetch_add(1, Ordering::SeqCst);
            let step = self
                .probes
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted probe available");
            if let Some(entered) = step.entered {
                entered.notify_one();
            }
            if let Some(release) = step.release {
                release.notified().await;
            }
            step.result
        }
    }

    /// Regression test for `consult()` epoch race under strict profile
    /// (`verify = Duration::ZERO`): when probe 2 settles `Current(1)` while
    /// probe 1 is in flight and receives `Current(2)`, probe 1 must NOT reuse
    /// the stale `Current(1)` settlement; it must re-probe and observe `2`.
    #[tokio::test]
    async fn strict_consult_reprobes_instead_of_returning_stale_mark_after_epoch_race() {
        use std::collections::VecDeque;
        use tokio::sync::Notify;

        let digest = the_digest_of("strict-epoch-race");
        let p1_entered = Arc::new(Notify::new());
        let p1_release = Arc::new(Notify::new());
        let probes = VecDeque::from([
            // Seed read stamps the cached entry with watermark 1.
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(1)),
            },
            // Probe 1 (P1): pauses while P2 settles watermark 1, then receives 2.
            ScriptedProbe {
                entered: Some(p1_entered.clone()),
                release: Some(p1_release.clone()),
                result: Ok(Some(2)),
            },
            // Probe 2 (P2): finishes first with watermark 1 and advances epoch.
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(1)),
            },
            // Probe 3 (P1 retry after seeing epoch mismatch under verify=0): returns 2.
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(2)),
            },
        ]);
        let ledger = Arc::new(ScriptedWatermarkLedger {
            grants: tokio::sync::Mutex::new(vec![a_grant(&digest)]),
            probes: std::sync::Mutex::new(probes),
            probe_count: AtomicUsize::new(0),
        });
        let cached = Arc::new(
            CachedTrustLedger::new(ledger.clone(), Duration::from_secs(60))
                .with_verify(Duration::ZERO),
        );

        // Seed cache with stamp Some(1).
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("seed read succeeds")
                .is_some()
        );

        // Start P1; it enters Probe 1 and pauses.
        let p1 = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        p1_entered.notified().await;

        // P2 settles Current(1), bumping epoch while P1 is in flight.
        assert!(matches!(cached.consult().await, Signal::Current(1)));

        // Foreign revocation happens in the ledger (watermark is now 2).
        ledger
            .revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revoke");

        // Release P1: it must NOT reuse P2's Current(1) under verify=0; it must
        // re-probe (Probe 3 -> Current(2)) and deny the revoked grant.
        p1_release.notify_one();
        let outcome = p1
            .await
            .expect("P1 task finishes")
            .expect("P1 read succeeds");
        assert!(
            outcome.is_none(),
            "strict profile must never reuse stale Current(1) after an epoch race"
        );
        assert_eq!(
            ledger.probe_count.load(Ordering::SeqCst),
            4,
            "P1 re-probed after losing the epoch race under verify=0"
        );
    }

    /// Regression test for `consult()` epoch race with a non-zero lease that
    /// already expired while probe 1 was stalled: probe 1 must re-probe rather
    /// than returning the expired settlement.
    #[tokio::test]
    async fn expired_lease_after_epoch_race_reprobes_instead_of_returning_stale_mark() {
        use std::collections::VecDeque;
        use tokio::sync::Notify;

        let digest = the_digest_of("expired-lease-epoch-race");
        let p1_entered = Arc::new(Notify::new());
        let p1_release = Arc::new(Notify::new());
        let lease = Duration::from_millis(30);
        let probes = VecDeque::from([
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(1)),
            },
            ScriptedProbe {
                entered: Some(p1_entered.clone()),
                release: Some(p1_release.clone()),
                result: Ok(Some(2)),
            },
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(1)),
            },
            ScriptedProbe {
                entered: None,
                release: None,
                result: Ok(Some(2)),
            },
        ]);
        let ledger = Arc::new(ScriptedWatermarkLedger {
            grants: tokio::sync::Mutex::new(vec![a_grant(&digest)]),
            probes: std::sync::Mutex::new(probes),
            probe_count: AtomicUsize::new(0),
        });
        let cached = Arc::new(
            CachedTrustLedger::new(ledger.clone(), Duration::from_secs(60)).with_verify(lease),
        );

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("seed read succeeds")
                .is_some()
        );
        // Wait for the seed lease to expire so P1 and P2 both probe.
        tokio::time::sleep(lease + Duration::from_millis(15)).await;

        let p1 = {
            let cached = cached.clone();
            let digest = digest.clone();
            tokio::spawn(async move {
                cached
                    .active_grant("acme", "trusted-repo", &digest, Utc::now())
                    .await
            })
        };
        p1_entered.notified().await;

        assert!(matches!(cached.consult().await, Signal::Current(1)));
        ledger
            .revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revoke");
        // Let P2's lease expire before releasing P1.
        tokio::time::sleep(lease + Duration::from_millis(15)).await;

        p1_release.notify_one();
        let outcome = p1
            .await
            .expect("P1 task finishes")
            .expect("P1 read succeeds");
        assert!(
            outcome.is_none(),
            "expired settlement must not be reused after an epoch race"
        );
        assert_eq!(ledger.probe_count.load(Ordering::SeqCst), 4);
    }

    /// Fail-closed recovery when `self.signal` mutex is poisoned: the standing
    /// lease is invalidated, the authority is re-probed and normal operation
    /// resumes cleanly.
    #[tokio::test]
    async fn poisoned_signal_mutex_fails_closed_and_recovers_cleanly() {
        let digest = the_digest_of("poisoned-signal");
        let fake = Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        fake.set_mark(1);
        let cached = Arc::new(
            CachedTrustLedger::new(fake.clone(), Duration::from_secs(60))
                .with_verify(Duration::from_secs(60)),
        );

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("initial populate")
                .is_some()
        );
        assert_eq!(fake.the_reads(), 1);

        // Poison the signal mutex and revoke behind the cache's back.
        let poisoned = cached.clone();
        let join = std::thread::spawn(move || {
            let _guard = poisoned.signal.lock().unwrap();
            panic!("simulated panic holding signal mutex");
        });
        assert!(join.join().is_err());

        fake.revoke_digest("acme", "trusted-repo", &digest, "other", "cve", Utc::now())
            .await
            .expect("foreign revoke");
        fake.set_mark(2);

        // Calling `mark_holds` while `signal` is poisoned must fail closed,
        // clear the lock-free lease and clear mutex poison so the next read
        // re-probes the authority instead of trusting the pre-panic lease.
        assert!(
            !cached.mark_holds(Signal::Current(1)),
            "poisoned signal mutex must reject mark_holds (fail closed)"
        );
        assert!(
            cached.lease.load_if_valid(Instant::now()).is_none(),
            "poison recovery cleared the lock-free lease"
        );
        assert!(
            cached.signal.lock().is_ok(),
            "signal mutex poison was cleared on recovery"
        );
        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("recovers fail-closed")
                .is_none(),
            "poisoned signal mutex must re-probe and honor the moved watermark"
        );
    }

    /// An overflowing `ttl` (`Duration::MAX`) fails closed without panicking
    /// and skips inserting an invalid expiration timestamp.
    #[tokio::test]
    async fn overflowing_ttl_fails_closed_without_panicking() {
        let digest = the_digest_of("huge-ttl");
        let fake = Arc::new(FakeLedger::new(vec![a_grant(&digest)]));
        let cached = CachedTrustLedger::new(fake.clone(), Duration::MAX);

        assert!(
            cached
                .active_grant("acme", "trusted-repo", &digest, Utc::now())
                .await
                .expect("does not panic on overflowing ttl")
                .is_some()
        );
        assert_eq!(cached.len(), 0, "overflowing ttl skips caching");
        assert_eq!(fake.the_reads(), 1);
    }

    // ---- Microbenchmark (ignored in normal CI; run in --release) ----

    struct BenchLedger {
        grants: HashMap<ContentDigest, TrustGrant>,
        reads: AtomicUsize,
    }

    impl BenchLedger {
        fn new(digests: &[ContentDigest]) -> Self {
            let mut grants = HashMap::with_capacity(digests.len());
            for digest in digests {
                grants.insert(digest.clone(), a_grant(digest));
            }
            Self {
                grants,
                reads: AtomicUsize::new(0),
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl TrustLedger for BenchLedger {
        async fn grant(&self, _grants: &[TrustGrant]) -> Result<(), CatalogError> {
            Ok(())
        }

        async fn revoke_decision(
            &self,
            _account: &str,
            _repository: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_decision_for_account(
            &self,
            _account: &str,
            _decision_id: &str,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn revoke_digest(
            &self,
            _account: &str,
            _repository: &str,
            _digest: &ContentDigest,
            _actor: &str,
            _reason: &str,
            _at: DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            Ok(0)
        }

        async fn active_grant(
            &self,
            _account: &str,
            _repository: &str,
            digest: &ContentDigest,
            at: DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .grants
                .get(digest)
                .filter(|grant| grant.is_active_at(at))
                .cloned())
        }

        async fn grants_of(
            &self,
            _account: &str,
            _repository: &str,
        ) -> Result<Vec<TrustGrant>, CatalogError> {
            Ok(Vec::new())
        }

        async fn revocation_watermark(&self) -> Result<Option<u64>, CatalogError> {
            Ok(Some(1))
        }
    }

    fn process_cpu_time_ns() -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid out-pointer to a `libc::timespec` struct.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        assert_eq!(rc, 0, "clock_gettime(CLOCK_PROCESS_CPUTIME_ID) failed");
        (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
    }

    fn nearest_rank_ns(sorted: &[u64], percentile: f64) -> u64 {
        assert!(!sorted.is_empty());
        let rank = ((sorted.len() as f64) * percentile).ceil() as usize;
        sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "microbenchmark: run with cargo test --release --lib trust::cache::tests::bench_trust_cache_hotpath -- --ignored --nocapture"]
    async fn bench_trust_cache_hotpath() {
        let sizes: [(usize, usize, usize); 2] = [
            // (cache_entries, hot_read_total_ops, churn_eviction_ops)
            (4_096, 16_000, 1_000),
            (65_536, 4_000, 200),
        ];
        let concurrencies = [1usize, 8usize];

        eprintln!(
            "{:<10} {:>8} {:>5} {:>8} {:>10} {:>10} {:>10} {:>10} {:>11} {:>10}",
            "scenario",
            "entries",
            "conc",
            "ops",
            "p50_us",
            "p95_us",
            "p99_us",
            "max_us",
            "ops/s",
            "cpu_us/op"
        );

        for (size, total_ops, churn_ops) in sizes {
            let digests: Arc<Vec<ContentDigest>> = Arc::new(
                (0..(size + churn_ops))
                    .map(|i| ContentDigest::of_bytes(format!("bench-digest-{size}-{i}").as_bytes()))
                    .collect(),
            );
            let ledger = Arc::new(BenchLedger::new(&digests));
            let cached = Arc::new(
                CachedTrustLedger::with_capacity(ledger.clone(), Duration::from_secs(300), size)
                    .with_verify(Duration::from_secs(300)),
            );

            let pop_start = Instant::now();
            let pop_cpu_start = process_cpu_time_ns();
            let at = Utc::now();
            for digest in &digests[..size] {
                let got = cached
                    .active_grant("acme", "trusted-repo", digest, at)
                    .await
                    .expect("populate succeeds");
                assert!(got.is_some());
            }
            let pop_wall = pop_start.elapsed();
            let pop_cpu_ms = (process_cpu_time_ns() - pop_cpu_start) as f64 / 1_000_000.0;
            assert_eq!(cached.len(), size);
            eprintln!(
                "# populated {size} entries in wall={:.2}ms cpu={:.2}ms",
                pop_wall.as_secs_f64() * 1_000.0,
                pop_cpu_ms
            );

            for conc in concurrencies {
                let ops_per_worker = total_ops / conc;
                let warmup_per_worker = 64usize;
                let reads_before = ledger.reads();
                let barrier = Arc::new(tokio::sync::Barrier::new(conc + 1));

                let mut handles = Vec::with_capacity(conc);
                for worker in 0..conc {
                    let cached = cached.clone();
                    let digests = digests.clone();
                    let barrier = barrier.clone();
                    handles.push(tokio::spawn(async move {
                        let mut seed: u64 =
                            0x9E37_79B9_7F4A_7C15 ^ ((worker as u64 + 1) * 0xBF58_476D_1CE4_E5B9);
                        for _ in 0..warmup_per_worker {
                            seed = seed
                                .wrapping_mul(6_364_136_223_846_793_005)
                                .wrapping_add(1_442_695_040_888_963_407);
                            let idx = ((seed >> 33) as usize) % size;
                            let res = cached
                                .active_grant("acme", "trusted-repo", &digests[idx], at)
                                .await
                                .expect("warmup read");
                            assert!(res.is_some());
                        }
                        barrier.wait().await;
                        let mut samples = Vec::with_capacity(ops_per_worker);
                        for _ in 0..ops_per_worker {
                            seed = seed
                                .wrapping_mul(6_364_136_223_846_793_005)
                                .wrapping_add(1_442_695_040_888_963_407);
                            let idx = ((seed >> 33) as usize) % size;
                            let t0 = Instant::now();
                            let res = cached
                                .active_grant("acme", "trusted-repo", &digests[idx], at)
                                .await
                                .expect("hot read");
                            let dt = t0.elapsed().as_nanos() as u64;
                            assert!(res.is_some());
                            samples.push(dt);
                        }
                        samples
                    }));
                }

                barrier.wait().await;
                let wall_start = Instant::now();
                let cpu_start = process_cpu_time_ns();
                let mut all_samples = Vec::with_capacity(ops_per_worker * conc);
                for h in handles {
                    all_samples.extend(h.await.expect("worker completes"));
                }
                let wall = wall_start.elapsed();
                let cpu_ns = process_cpu_time_ns() - cpu_start;
                assert_eq!(
                    ledger.reads(),
                    reads_before,
                    "all hot reads must hit the cache"
                );

                all_samples.sort_unstable();
                let actual_ops = all_samples.len();
                let p50 = nearest_rank_ns(&all_samples, 0.50) as f64 / 1_000.0;
                let p95 = nearest_rank_ns(&all_samples, 0.95) as f64 / 1_000.0;
                let p99 = nearest_rank_ns(&all_samples, 0.99) as f64 / 1_000.0;
                let max = *all_samples.last().unwrap() as f64 / 1_000.0;
                let ops_per_sec = actual_ops as f64 / wall.as_secs_f64();
                let cpu_us_per_op = (cpu_ns as f64 / 1_000.0) / actual_ops as f64;
                eprintln!(
                    "{:<10} {:>8} {:>5} {:>8} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>11.0} {:>10.2}",
                    "hot_read",
                    size,
                    conc,
                    actual_ops,
                    p50,
                    p95,
                    p99,
                    max,
                    ops_per_sec,
                    cpu_us_per_op
                );
            }

            // Full-cache churn/eviction measurement (single worker, 100% miss + LRU eviction).
            let reads_before = ledger.reads();
            let wall_start = Instant::now();
            let cpu_start = process_cpu_time_ns();
            let mut churn_samples = Vec::with_capacity(churn_ops);
            for digest in &digests[size..(size + churn_ops)] {
                let t0 = Instant::now();
                let res = cached
                    .active_grant("acme", "trusted-repo", digest, at)
                    .await
                    .expect("churn read");
                let dt = t0.elapsed().as_nanos() as u64;
                assert!(res.is_some());
                churn_samples.push(dt);
            }
            let wall = wall_start.elapsed();
            let cpu_ns = process_cpu_time_ns() - cpu_start;
            assert_eq!(ledger.reads(), reads_before + churn_ops);
            assert_eq!(cached.len(), size);

            churn_samples.sort_unstable();
            let p50 = nearest_rank_ns(&churn_samples, 0.50) as f64 / 1_000.0;
            let p95 = nearest_rank_ns(&churn_samples, 0.95) as f64 / 1_000.0;
            let p99 = nearest_rank_ns(&churn_samples, 0.99) as f64 / 1_000.0;
            let max = *churn_samples.last().unwrap() as f64 / 1_000.0;
            let ops_per_sec = churn_ops as f64 / wall.as_secs_f64();
            let cpu_us_per_op = (cpu_ns as f64 / 1_000.0) / churn_ops as f64;
            eprintln!(
                "{:<10} {:>8} {:>5} {:>8} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>11.0} {:>10.2}",
                "evict", size, 1, churn_ops, p50, p95, p99, max, ops_per_sec, cpu_us_per_op
            );
        }
    }
}
