//! The budget a multipart write session draws its parts and its life from
//! (HSP-403).
//!
//! The store names no budget of its own: the seam is DECLARED here and
//! the deployment injects the implementation, the same way the capability
//! matrix travels with the profile. What the session draws:
//!
//! - one **session slot** when the staging stream opens, held until the
//!   session dies -- commit, abort, or drop -- so the sessions class of
//!   the joint budget bounds the live staging streams;
//! - the **bytes of the part being built** (up to `part_size`) and the
//!   **bytes of every part pending** in flight, held until the part is
//!   collected, so the multipart class bounds the parts pending and the
//!   one being built together;
//! - the bytes of every part a server-side **copy** moves, held while the
//!   copy flies.
//!
//! A saturated admission is `None`: finite, named by the store as
//! `BlobError::Unavailable` with the budget named in the reason, and it
//! answers BEFORE any byte is staged -- a session slot refused never even
//! touches the object store. The guard is RAII: whatever way the session
//! dies, every reservation returns.

/// The budget of the multipart write sessions of one store (HSP-403).
///
/// The methods are sync on purpose: the session's flight path already
/// waits with its own bounds (one part at a time over
/// `max_inflight_parts`, the part upload under `UPLOAD_TIMEOUT`), and the
/// budget's answer must be finite and named, never an unbounded await
/// inside the store. Backpressure comes from the session's own waiting;
/// the budget's saturation is a typed refusal.
pub trait TransferBudget: Send + Sync + 'static {
    /// One more live staging stream, or `None` when the sessions class is
    /// saturated. The guard holds the slot until it dies.
    fn try_open_session(&self) -> Option<Box<dyn SessionGuard>>;

    /// The bytes of one part -- the one being built, or the one flying --
    /// or `None` when the class's share cannot hold them. The guard holds
    /// the reservation until it dies.
    fn try_reserve_bytes(&self, bytes: usize) -> Option<Box<dyn BytesGuard>>;
}

/// One live staging stream of the sessions class (HSP-403).
///
/// Dropping the guard returns the slot: the session died -- commit,
/// abort, or drop -- and the class can admit whoever follows.
pub trait SessionGuard: Send + Sync {}

/// The bytes of one part -- pending, being built, or flying (HSP-403).
///
/// Dropping the guard returns the bytes to the class's share: the part
/// was collected (its bytes left this process), the staging died, or the
/// session did.
pub trait BytesGuard: Send + Sync {}
