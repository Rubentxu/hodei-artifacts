//! The declared capabilities of an S3-compatible backend, per operation.
//!
//! `head_bucket` proves access and nothing else. Whether the backend
//! honors `If-None-Match` on a PUT, `If-Match` on a DELETE, whether it
//! serves ranges or preserves user metadata: none of that can be
//! inferred from a probe, and a store that sends a precondition nobody
//! accredited is a store that degrades silently -- the collector is
//! told `Applied` for a deletion nobody can prove, and a duplicate
//! create is believed atomic when no server promised it.
//!
//! So the capability claim is **declared**, not assumed: for each
//! operation the store relies on, one of four states, with the source
//! and the date of the declaration:
//!
//! - [`CapabilityState::Documented`]: the backend's own documentation
//!   states the behavior for the declared version.
//! - [`CapabilityState::Observed`]: a suite of this workspace measured
//!   it against the pinned bench (the version and digest travel with
//!   the profile's source).
//! - [`CapabilityState::Unsupported`]: measured or documented as NOT
//!   honored: the store never sends it.
//! - [`CapabilityState::Unknown`]: not audited. It is **not** `false`
//!   and it is **not** a pass: the store takes the conservative path,
//!   and the boot says so out loud.
//!
//! The config names the profile (`[content.s3] profile = "aws"`); the
//! handlers never branch on the vendor: they ask the declared matrix.
//! A profile whose endpoint declaration is missing or unknown runs the
//! conservative path for everything -- slower where the fallback costs,
//! limited where there is no safe fallback, and informed at boot, never
//! wrong.

use std::fmt;

/// The declaration's date: every state below was fixed on this day
/// against the source its profile names. A later audit updates the
/// states and this date together.
pub const DECLARATION_DATE: &str = "2026-12-06";

/// One operation of the S3 protocol whose guarantee depends on the
/// backend, and that this store's behavior relies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum S3Operation {
    /// `PutObject` with `If-None-Match: *`: create-if-absent.
    ConditionalPut,
    /// `CompleteMultipartUpload` with `If-None-Match: *`: the atomic
    /// point of the multipart copy's destination.
    ConditionalMultipartComplete,
    /// `CopyObject` with `If-None-Match: *` on the destination key.
    ConditionalCopyDestination,
    /// `CopyObject` with `x-amz-copy-source-if-match`: the source
    /// version the copy moves is the marked one.
    ConditionalCopySource,
    /// `DeleteObject` with `If-Match`: the version that dies is the
    /// marked one.
    ConditionalDelete,
    /// `ListParts` and the prefix resume of an in-flight multipart
    /// upload (the journal's handle).
    MultipartResume,
    /// `GetObject` with `Range` serving exactly the requested window.
    RangeRead,
    /// `Content-MD5` checked by the server on `PutObject` and
    /// `UploadPart`: the integrity condition of the parts.
    PartChecksum,
    /// The object's user metadata (`hodei-sha256`) is preserved and
    /// served: the stamp that proves a pre-existing object is the
    /// content.
    DigestStamp,
    /// Every object carries an ETag that identifies its version: the
    /// marker the collector conditions on.
    VersionMarker,
}

impl S3Operation {
    /// The name the reports and the boot message use.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConditionalPut => "conditional put (If-None-Match on PutObject)",
            Self::ConditionalMultipartComplete => {
                "conditional complete (If-None-Match on CompleteMultipartUpload)"
            }
            Self::ConditionalCopyDestination => {
                "conditional copy destination (If-None-Match on CopyObject)"
            }
            Self::ConditionalCopySource => {
                "conditional copy source (copy-source-if-match on CopyObject)"
            }
            Self::ConditionalDelete => "conditional delete (If-Match on DeleteObject)",
            Self::MultipartResume => "multipart resume (ListParts)",
            Self::RangeRead => "range read (Range on GetObject)",
            Self::PartChecksum => "part checksum (Content-MD5)",
            Self::DigestStamp => "digest stamp (user metadata hodei-sha256)",
            Self::VersionMarker => "version marker (ETag per version)",
        }
    }
}

impl fmt::Display for S3Operation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The declared state of one capability of one profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapabilityState {
    /// The backend's own documentation states it, for the declared
    /// version.
    Documented,
    /// A suite of this workspace measured it against the pinned bench.
    Observed,
    /// Measured or documented as NOT honored: never sent.
    Unsupported,
    /// Not audited. Neither supported nor refused: conservative path.
    Unknown,
}

impl CapabilityState {
    /// Whether the store may send the operation and believe its
    /// verdict. `Unknown` does not accredit: unknown is not a pass.
    pub fn accredits(&self) -> bool {
        matches!(self, Self::Documented | Self::Observed)
    }

    /// The word the reports use.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Documented => "documented",
            Self::Observed => "observed",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for CapabilityState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The backend family an endpoint belongs to: the key that selects the
/// declared matrix. The config names it as a string; a name outside
/// the set is a configuration error, not a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum S3BackendProfile {
    /// AWS S3, the reference service.
    Aws,
    /// Garage v2, the lean deployment's choice (LST-10).
    Garage,
    /// RustFS, the real-S3 bench of HSP-139, pinned by digest.
    Rustfs,
    /// SeaweedFS, external; not audited in this declaration.
    Seaweedfs,
    /// Ceph (RGW), external; not audited in this declaration.
    Ceph,
    /// LocalStack 4.14, the development bench of HSP-116.
    Localstack,
    /// The endpoint's family is not declared (or the deployment chose
    /// it): everything conservative.
    #[default]
    Unknown,
}

impl S3BackendProfile {
    /// The profile named by the configuration, or `None` when the name
    /// is not one of the declared families (the caller refuses it: an
    /// incompatible profile is explicit, never guessed).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "aws" => Some(Self::Aws),
            "garage" => Some(Self::Garage),
            "rustfs" => Some(Self::Rustfs),
            "seaweedfs" => Some(Self::Seaweedfs),
            "ceph" => Some(Self::Ceph),
            "localstack" => Some(Self::Localstack),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// The configuration name of the profile.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Garage => "garage",
            Self::Rustfs => "rustfs",
            Self::Seaweedfs => "seaweedfs",
            Self::Ceph => "ceph",
            Self::Localstack => "localstack",
            Self::Unknown => "unknown",
        }
    }

    /// What version the declaration is anchored to, and who said it.
    pub fn the_source(&self) -> &'static str {
        match self {
            Self::Aws => {
                "AWS S3 user guide, conditional writes (If-None-Match and If-Match on \
                 PutObject, CompleteMultipartUpload and CopyObject) and DeleteObject API \
                 (If-Match, 412/409 semantics); docs.aws.amazon.com"
            }
            Self::Garage => {
                "Garage v2 (branch main-v2) S3 compatibility reference \
                 (doc/book/reference-manual/s3-compatibility.md): multipart endpoints \
                 implemented, versioning and Object Lock missing; conditional headers \
                 NOT declared in the page consulted"
            }
            Self::Rustfs => {
                "HSP-139 (hsp139_rustfs_conformance) against \
                 rustfs/rustfs:latest, pinned digest 0dff1515"
            }
            Self::Seaweedfs => {
                "no audit in this declaration; the state below is unknown, not false"
            }
            Self::Ceph => "no audit in this declaration; the state below is unknown, not false",
            Self::Localstack => {
                "HSP-116 and HSP-139 batteries, and the HSP-402 probes of \
                 hsp402_s3_capabilities, against localstack/localstack:4.14. \
                 The probes measured 2026-12-06 that this bench does NOT honor \
                 `If-Match` on DeleteObject (it deletes unconditionally): \
                 conditional delete is declared unsupported, and the collector \
                 limits itself on this bench"
            }
            Self::Unknown => "no family declared: the store assumes nothing",
        }
    }
}

impl fmt::Display for S3BackendProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The declared matrix of one profile: the state of every operation the
/// store relies on. Built once per profile; the handlers ask it instead
/// of branching on the vendor.
#[derive(Debug, Clone, Copy)]
pub struct S3Capabilities {
    profile: S3BackendProfile,
    states: [CapabilityState; 10],
}

impl S3Capabilities {
    /// The declared matrix of the profile. The declaration is the
    /// product's word: a state here is either documented by the backend
    /// for the declared version or measured by a suite that names the
    /// bench; anything else is `unknown`, and unknown does not accredit.
    pub fn for_profile(profile: S3BackendProfile) -> Self {
        use CapabilityState::{Documented, Observed, Unknown, Unsupported};
        let states = match profile {
            // AWS documents the conditional family on PutObject,
            // CompleteMultipartUpload and CopyObject (both If-None-Match
            // and If-Match), If-Match on DeleteObject (412 on mismatch,
            // 409 for concurrent writers), the multipart surface, ranges
            // and user metadata.
            S3BackendProfile::Aws => [Documented; 10],
            // Garage v2: the seven multipart endpoints are implemented
            // (ListParts included); versioning and Object Lock are
            // missing and MUST NOT be promised. The conditional headers
            // are not declared by the compatibility page consulted: the
            // conservative path runs until a probe or the backend's word
            // accredits them.
            S3BackendProfile::Garage => [
                Unknown,    // ConditionalPut
                Unknown,    // ConditionalMultipartComplete
                Unknown,    // ConditionalCopyDestination
                Unknown,    // ConditionalCopySource
                Unknown,    // ConditionalDelete
                Documented, // MultipartResume (all seven endpoints implemented)
                Unknown,    // RangeRead
                Unknown,    // PartChecksum
                Unknown,    // DigestStamp
                Unknown,    // VersionMarker
            ],
            // RustFS, the real-S3 bench of HSP-139: the battery observed
            // the create-if-absent refusal, the ranges, the multipart
            // battery with Content-MD5 parts and the digest stamp. What
            // the battery never measured stays unknown.
            S3BackendProfile::Rustfs => [
                Observed, // ConditionalPut (ac4: refused duplicate, 412)
                Unknown,  // ConditionalMultipartComplete
                Unknown,  // ConditionalCopyDestination
                Unknown,  // ConditionalCopySource
                Unknown,  // ConditionalDelete
                Observed, // MultipartResume (the multipart battery)
                Observed, // RangeRead (ac4: 4-byte range served)
                Observed, // PartChecksum (Content-MD5 parts accepted)
                Observed, // DigestStamp (the battery's dedupe by stamp)
                Unknown,  // VersionMarker
            ],
            // SeaweedFS and Ceph: not audited here. Nothing is promised
            // and nothing is refused on their behalf.
            S3BackendProfile::Seaweedfs => [Unknown; 10],
            S3BackendProfile::Ceph => [Unknown; 10],
            // LocalStack 4.14, the daily bench: what the HSP-402 probes
            // measured against the pinned image, plus what the HSP-116
            // and HSP-139 batteries exercise on every run.
            S3BackendProfile::Localstack => [
                Observed,    // ConditionalPut (the batteries refuse a duplicate)
                Observed,    // ConditionalMultipartComplete (HSP-402 probe)
                Observed,    // ConditionalCopyDestination (HSP-402 probe)
                Observed,    // ConditionalCopySource (HSP-402 probe)
                Unsupported, // ConditionalDelete (HSP-402 probe: deletes UNCONDITIONALLY)
                Observed,    // MultipartResume (ListParts in the batteries)
                Observed,    // RangeRead (ac4/fidelity)
                Observed,    // PartChecksum (Content-MD5 in every battery)
                Observed,    // DigestStamp (dedupe by stamp in every battery)
                Observed,    // VersionMarker (HSP-402 probe)
            ],
            // No family declared: the store assumes nothing.
            S3BackendProfile::Unknown => [Unknown; 10],
        };
        Self { profile, states }
    }

    /// The profile the matrix belongs to.
    pub fn profile(&self) -> S3BackendProfile {
        self.profile
    }

    /// The declared state of one operation.
    pub fn state(&self, operation: S3Operation) -> CapabilityState {
        self.states[operation as usize]
    }

    /// Whether the store may send the operation and believe its
    /// verdict: documented or observed. Unknown and unsupported never
    /// accredit -- unknown is not a pass, and unsupported is not sent.
    pub fn accredits(&self, operation: S3Operation) -> bool {
        self.state(operation).accredits()
    }

    /// The operations this profile does NOT accredit, with their
    /// states: the list the boot reports ("se limita y lo informa"),
    /// and the rows of the declaration report.
    pub fn the_limits(&self) -> Vec<(S3Operation, CapabilityState)> {
        let mut limits: Vec<_> = (0..self.states.len())
            .filter(|index| !self.states[*index].accredits())
            .map(|index| (S3Operation::from_index(index), self.states[index]))
            .collect();
        limits.sort();
        limits
    }

    /// The declaration's date: when these states were fixed.
    pub fn the_declaration_date(&self) -> &'static str {
        DECLARATION_DATE
    }

    /// Who said what this matrix says.
    pub fn the_source(&self) -> &'static str {
        self.profile.the_source()
    }
}

impl S3Operation {
    /// The operation at one index of the declared matrix.
    fn from_index(index: usize) -> Self {
        let order = [
            Self::ConditionalPut,
            Self::ConditionalMultipartComplete,
            Self::ConditionalCopyDestination,
            Self::ConditionalCopySource,
            Self::ConditionalDelete,
            Self::MultipartResume,
            Self::RangeRead,
            Self::PartChecksum,
            Self::DigestStamp,
            Self::VersionMarker,
        ];
        order[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unknown does not accredit: unknown is not a pass.
    #[test]
    fn unknown_is_neither_supported_nor_a_pass() {
        let conservative = S3Capabilities::for_profile(S3BackendProfile::Unknown);
        for index in 0..conservative.states.len() {
            let operation = S3Operation::from_index(index);
            assert_eq!(
                conservative.state(operation),
                CapabilityState::Unknown,
                "the conservative profile declares nothing"
            );
            assert!(
                !conservative.accredits(operation),
                "unknown does not accredit {operation}"
            );
        }
    }

    /// Documented and observed accredit; unsupported and unknown do not.
    #[test]
    fn only_documented_and_observed_accredit() {
        for state in [
            CapabilityState::Documented,
            CapabilityState::Observed,
            CapabilityState::Unsupported,
            CapabilityState::Unknown,
        ] {
            assert_eq!(
                state.accredits(),
                matches!(
                    state,
                    CapabilityState::Documented | CapabilityState::Observed
                ),
                "the accreditation rule is the same for every state: {state:?}"
            );
        }
    }

    /// A name outside the set is not a guess: `None`, and the caller
    /// refuses the configuration explicitly.
    #[test]
    fn an_unknown_profile_name_is_not_silently_accepted() {
        assert_eq!(
            S3BackendProfile::from_name("aws"),
            Some(S3BackendProfile::Aws)
        );
        assert_eq!(
            S3BackendProfile::from_name("Garage"),
            Some(S3BackendProfile::Garage),
            "the name is case-insensitive"
        );
        assert_eq!(S3BackendProfile::from_name("minio"), None);
        assert_eq!(S3BackendProfile::from_name(""), None);
    }

    /// The limits list names exactly what the profile does not
    /// accredit, with the state each one carries.
    #[test]
    fn the_limits_list_is_the_unaccredited_half_of_the_matrix() {
        let aws = S3Capabilities::for_profile(S3BackendProfile::Aws);
        assert!(
            aws.the_limits().is_empty(),
            "the AWS profile accredits every operation it documents"
        );
        let garage = S3Capabilities::for_profile(S3BackendProfile::Garage);
        let limits = garage.the_limits();
        assert!(
            limits.contains(&(S3Operation::ConditionalDelete, CapabilityState::Unknown)),
            "the garage profile does not accredit conditional delete: {limits:?}"
        );
        assert!(
            limits.contains(&(S3Operation::RangeRead, CapabilityState::Unknown)),
            "the garage profile does not accredit ranges either: {limits:?}"
        );
        assert_eq!(
            limits.len(),
            9,
            "only multipart resume is documented: {limits:?}"
        );
    }
}
