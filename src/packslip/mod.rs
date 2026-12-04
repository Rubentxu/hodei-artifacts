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

/// The reason the maintained state of the profile gives when a publication
/// tries to rewrite it.
///
/// The reason is **explicit** on purpose: a `409` that says "the path
/// already holds another content" is the answer of the policy of the
/// repository, and the answer of the policy of the repository is not the
/// answer of the profile. This one says that the state of the profile is
/// append-only, and that it is so **whatever the repository says about
/// replacing its content**.
pub const APPEND_ONLY_REASON: &str = "the maintained state of the packslip profile is append-only: a withdrawal and a sequence are \
     published once and are never rewritten";

/// Whether the path of an asset is part of the **maintained state** of the
/// profile: the withdrawals and the sequences.
///
/// The state is at `packslip/{project}/withdrawn/{version}` and
/// `packslip/{project}/sequence/{number}`. It is not the content of a
/// release: it is what the profile reads to know which versions are
/// withdrawn and which sequence the list carries.
///
/// The shape is the shape the reader of the lists reads, and it is read the
/// same way here: the project is **one segment** and the name is **one
/// segment**. A path with more segments is not a state that the reader
/// reads, but it is inside the directory of the state, and it is treated as
/// state: a stricter reading is safer than a hole.
///
/// The state is **append-only** — by the profile, and not by the policy of
/// the repository — and it belongs to the account the profile signs over: a
/// withdrawal that could be removed would put a withdrawn release back in
/// the list as an active one, and a published sequence that could be
/// rewritten would let any principal move the sequence of the list at will.
/// Publishing a **new** sequence at a **new** address is how the publisher
/// advances it; what the profile refuses is to rewrite or to erase the one
/// that is already published.
pub fn is_maintained_state(path: &str) -> bool {
    let mut segments = path.split('/');
    let (Some(releases), Some(project), Some(kind), Some(name)) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    releases == RELEASES
        && !project.is_empty()
        && matches!(kind, WITHDRAWN | SEQUENCE)
        && !name.is_empty()
}

/// Whether the account is the one the profile signs over: the owner of the
/// maintained state.
///
/// The withdrawals and the sequences are **not** content of a release:
/// they carry no signature of their own, and the deployment reads them and
/// signs what they say with the identity of the deployment. They belong to
/// the account the profile signs over, and to nobody else: an upload
/// permission is a permission to publish a bundle, and a bundle is
/// verified by the client against the key of its vendor — a withdrawal is
/// verified by nobody.
///
/// A deployment **without** a profile owns nothing, and it reserves
/// nothing: the shape of the state is ordinary content in its repositories.
pub fn may_maintain(profile: &Profile, account: &str) -> bool {
    profile.is_enabled() && profile.account == account
}

/// Whether the path is the maintained state **of the profile**: the state
/// that the deployment reads and signs.
///
/// The state lives in the repository the profile publishes in, in the
/// account the profile signs over. A repository is resolved in the account
/// of whoever asks, so the state of the deployment is out of the reach of
/// any other account, and the reservation is scoped to that repository and
/// to that account: in no other repository is the shape reserved, and in no
/// other account is the state of the deployment.
pub fn is_the_maintained_state(
    profile: &Profile,
    account: &str,
    repository: &str,
    path: &str,
) -> bool {
    is_maintained_state(path) && may_maintain(profile, account) && profile.repository == repository
}

/// Whether the public address of the deployment is the host of the project.
///
/// The comparison is of the **host**: the port and the scheme say how the
/// deployment is reached, and not which host the client is reading. A
/// deployment that serves on a port publishes the list of the same host it
/// serves, and a comparison of the whole address would refuse to serve a
/// list that the client reads correctly.
pub fn the_origin_serves_the_project(origin: &str, project: &str) -> bool {
    url::Url::parse(origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .is_some_and(|host| host.eq_ignore_ascii_case(project))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile of a deployment: the account of the deployment, and the
    /// repository it publishes in.
    fn a_profile() -> Profile {
        Profile {
            account: "acme".to_string(),
            project: "mytool.example.com".to_string(),
            repository: "packslip".to_string(),
            list_ttl_secs: 86_400,
            ..Default::default()
        }
    }

    #[test]
    fn the_state_is_the_withdrawals_and_the_sequences_of_a_project() {
        assert!(is_maintained_state(
            "packslip/mytool.example.com/withdrawn/1.0.0"
        ));
        assert!(is_maintained_state(
            "packslip/mytool.example.com/sequence/1"
        ));
        assert!(is_maintained_state(
            "packslip/other.example.com/withdrawn/1.0.0"
        ));
    }

    #[test]
    fn a_path_that_is_not_the_state_is_not_the_state() {
        // The releases are content, and the state is not.
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/1.0.0/mytool"
        ));
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/1.0.0/packslip.sigstore.json"
        ));
        // The name of the directory is the name of the state, and not a
        // prefix of it: `withdrawnevil` is another directory.
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/withdrawnevil/1.0.0"
        ));
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/sequences/1"
        ));
        // A state without a name is not a state: the reader reads a file
        // under the directory of the state, and not the directory itself.
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/withdrawn"
        ));
        assert!(!is_maintained_state("packslip/mytool.example.com/sequence"));
        // The state of another profile is not the state of this one.
        assert!(!is_maintained_state(
            "releases/mytool.example.com/withdrawn/1.0.0"
        ));
        assert!(!is_maintained_state("packslip//withdrawn/1.0.0"));
        assert!(!is_maintained_state(
            "packslip/mytool.example.com/withdrawn/"
        ));
    }

    #[test]
    fn the_state_is_read_the_way_the_reader_reads_it() {
        // The project is one segment: a project of two segments would read a
        // state that the reservation does not cover.
        assert!(!is_maintained_state("packslip/a/b/withdrawn/1.0.0"));
        // A name with a slash inside it is not a name: the reader does not
        // read it, but it is inside the directory of the state.
        assert!(is_maintained_state(
            "packslip/mytool.example.com/withdrawn/1.0.0/extra"
        ));
    }

    #[test]
    fn only_the_account_of_the_profile_owns_the_state() {
        let profile = a_profile();
        assert!(may_maintain(&profile, "acme"));
        assert!(!may_maintain(&profile, "other"));
        // A deployment without a profile owns nothing, and it reserves
        // nothing.
        let disabled = Profile::disabled();
        assert!(!may_maintain(&disabled, "acme"));
        assert!(!may_maintain(&disabled, ""));
    }

    #[test]
    fn the_state_is_the_state_of_the_repository_of_the_profile() {
        let profile = a_profile();
        let path = "packslip/mytool.example.com/withdrawn/1.0.0";
        assert!(is_the_maintained_state(&profile, "acme", "packslip", path));
        // Another repository of the account of the profile is ordinary
        // content: the profile reads the state of one repository.
        assert!(!is_the_maintained_state(&profile, "acme", "other", path));
        // Another account does not reach the state of the deployment: its
        // repository of the same name is its own.
        assert!(!is_the_maintained_state(
            &profile, "other", "packslip", path
        ));
        // A deployment without a profile reserves nothing.
        let disabled = Profile::disabled();
        assert!(!is_the_maintained_state(
            &disabled, "acme", "packslip", path
        ));
    }

    #[test]
    fn the_list_is_served_at_the_host_of_the_project() {
        assert!(the_origin_serves_the_project(
            "https://mytool.example.com",
            "mytool.example.com"
        ));
        // The host is compared, and not the whole address: the port says
        // how the deployment is reached, and not which host is read.
        assert!(the_origin_serves_the_project(
            "https://mytool.example.com:8443",
            "mytool.example.com"
        ));
        assert!(the_origin_serves_the_project(
            "http://mytool.example.com",
            "mytool.example.com"
        ));
        // The host is compared without regard to the case.
        assert!(the_origin_serves_the_project(
            "https://MyTool.Example.com",
            "mytool.example.com"
        ));
        // Another host is another project.
        assert!(!the_origin_serves_the_project(
            "https://other.example.com",
            "mytool.example.com"
        ));
        assert!(!the_origin_serves_the_project(
            "https://mytool.example.com.evil.test",
            "mytool.example.com"
        ));
        // An address that is not an address names no host.
        assert!(!the_origin_serves_the_project(
            "not an address",
            "mytool.example.com"
        ));
    }
}
