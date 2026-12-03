//! The packslip profile: signed releases and signed release lists.
//!
//! The profile is written down at <https://packslip.dev/release/v1/> and it
//! is the profile `mise` reads through its `packslip:` backend. This
//! module is the part of Hodei that speaks it:
//!
//! - [`keys`] reads and writes the Ed25519 keys of the profile, in the
//!   minisign format the reference tooling uses;
//! - [`document`] reads and writes the two documents of the profile — the
//!   release and the release list — inside a sigstore bundle.
//!
//! # What Hodei is in this profile
//!
//! Hodei is **not** a repackager: it does not re-sign what a vendor
//! signed, and it never speaks for a vendor. It is two things, and they
//! are different:
//!
//! - the **publisher** of a tool of its own: the bundles it serves are
//!   signed with Hodei's own key, and the release list it signs names
//!   them;
//! - a **stamper**: it approves releases of other vendors, and the
//!   approval it signs says that *Hodei* approved them, with Hodei's own
//!   identity, while the signature of the vendor still is what accredits
//!   the bundle.
//!
//! The two identities are two different keys, and they are two different
//! keys on purpose: an approval signed with the key of the publisher of a
//! tool would be a signature that could be read as the vendor's, and that
//! is exactly what an approval must never be.
//!
//! There are **three** keys in the profile — the publisher, the stamper and
//! the vendor — and the deployment refuses to boot when two of them are the
//! same key. The separation is not an aspiration of the documentation: it is
//! a condition of the boot, and it is checked by key id and by key material,
//! never by path.
//!
//! # The bytes
//!
//! A bundle is stored **unaltered**. Hodei does not rewrite a bundle to
//! change an URL in it, and it does not repack an artifact: the bytes it
//! serves are the bytes the publisher gave it, and the digest it keeps is
//! the digest of those bytes. That is what makes the vendor's signature
//! meaningful downstream, and it is why a mirror of a bundle is a mirror
//! and not a new release.

pub mod document;
pub mod keys;
pub mod profile;

pub use document::{
    Artifact, Digest, DocumentError, Identity, MEDIA_TYPE, PAYLOAD_TYPE, RELEASE_PREDICATE,
    RELEASES_PREDICATE, Release, ReleaseList, ReleaseRef, STATEMENT_TYPE, Statement, Subject,
};
pub use keys::{KeyError, PublicKey, SecretKey};
pub use profile::{Profile, Signer};
