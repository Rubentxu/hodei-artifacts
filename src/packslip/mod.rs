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
//! same key, or when two vendors are declared with the same key. The
//! separation is not an aspiration of the documentation: it is a condition of
//! the boot, and it is checked by key id and by key material, never by path.
//!
//! And the profile signs **always** over its own account: the lists it
//! serves describe the repository of the deployment and never the repository
//! of whoever asks. A list signed with the publisher of the deployment that
//! described the releases of somebody else would be indistinguishable from a
//! list of the deployment's own releases.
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

/// The prefix of the releases of the profile inside a raw repository.
pub const RELEASES: &str = "packslip";

/// The directory of the withdrawals of a project.
pub const WITHDRAWN: &str = "withdrawn";

/// The directory of the sequences of a project.
pub const SEQUENCE: &str = "sequence";

/// Whether the path of an asset is part of the **maintained state** of the
/// profile: the withdrawals and the sequences.
///
/// The state is at `packslip/{project}/withdrawn/{version}` and
/// `packslip/{project}/sequence/{number}`. It is not the content of a
/// release: it is what the profile reads to know which versions are
/// withdrawn and which sequence the list carries.
///
/// The state is **append-only** and it belongs to the account the profile
/// signs over: a withdrawal that could be removed would put a withdrawn
/// release back in the list as an active one, and a sequence that could be
/// pushed would refuse every list that comes after it.
pub fn is_maintained_state(path: &str) -> bool {
    let mut segments = path.split('/');
    let (Some(releases), Some(_project), Some(kind)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return false;
    };
    releases == RELEASES && matches!(kind, WITHDRAWN | SEQUENCE)
}

/// Whether the account may write the maintained state of the profile.
///
/// The withdrawals and the sequences are **not** content of a release:
/// they carry no signature of their own, and the deployment reads them and
/// signs what they say with the identity of the deployment. They belong to
/// the account the profile signs over, and to nobody else: an upload
/// permission is a permission to publish a bundle, and a bundle is
/// verified by the client against the key of its vendor — a withdrawal is
/// verified by nobody.
///
/// A deployment without a profile reserves the namespace anyway: there is
/// nobody to own it, and a namespace that is open when the profile is
/// closed is a namespace that opens again when the profile is on.
pub fn may_maintain(profile: &Profile, account: &str) -> bool {
    profile.is_enabled() && profile.account == account
}
