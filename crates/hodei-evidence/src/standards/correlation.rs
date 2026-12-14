//! The correlation of identities: when two names are the same thing.
//!
//! The M2 UAT says it: "Given SBOM component uses PURL and registry/
//! artifact source uses digest/coordinates, when normalization correlates
//! identities, then deterministic mapping is recorded with source and
//! confidence. Ambiguous mapping remains ambiguous and cannot silently
//! satisfy trust requirements."
//!
//! So the correlation answers three questions and refuses to answer a
//! fourth:
//!
//! - **Do these two identities name the same thing?** When they do, the
//!   answer is a mapping with a confidence.
//! - **How sure are we?** A mapping that came out of a deterministic rule
//!   is a verdict; a mapping that came out of a name that merely looks
//!   alike is a hint.
//! - **Is the mapping usable as a verdict?** [`MappingConfidence::is_verdict`]
//!   answers it, and the answer is no for anything that was not confirmed.
//!
//! # The rule that cannot be broken
//!
//! **An ambiguity is never resolved by guessing.** When two candidates
//! match equally well, the correlation says so and stops. The threat model
//! is explicit: "ambiguous mapping remains unresolved/low confidence" and
//! "no heuristic merge can silently satisfy high-assurance policy".

use crate::domain::content::ContentDigest;
use crate::domain::standards::identity::{ExternalIdentity, IdentityNamespace, MappingConfidence};
use crate::domain::standards::sbom::Sbom;
use std::collections::BTreeMap;

/// Why two things could not be correlated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CorrelationError {
    /// The two identities are of different namespaces and cannot be
    /// compared.
    #[error("the two identities live in different namespaces: {left} and {right}")]
    DifferentNamespaces {
        /// The namespace of the first one.
        left: String,
        /// The namespace of the second one.
        right: String,
    },
    /// The two identities cannot name the same thing.
    #[error("the two identities cannot name the same thing: {0}")]
    NotComparable(String),
}

/// What a correlation rested on.
///
/// The basis is part of the result, so that a reader can tell a comparison
/// made by a versioned rule from a comparison of digests, and both from the
/// names this version does not read. An identity this version does not read
/// is never merged into something it is not: the basis says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrelationBasis {
    /// Both names were read and compared by a versioned canonicalization.
    CanonicalRule {
        /// The version of the rule that compared them.
        rule: String,
    },
    /// Both names are digests, and the digests are the names of the bytes.
    Digest,
    /// A name this version does not read: the correlation stays explicit
    /// and nothing is merged.
    UnsupportedIdentity {
        /// Why each unreadable name could not be read.
        reasons: Vec<String>,
    },
}

/// The result of correlating the identities of two things.
///
/// The result says whether the things are the same, how sure Hodei is, and
/// why. A result that is not certain is a hint, and it says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correlation {
    /// Whether the two things are the same.
    pub same: bool,
    /// How sure Hodei is of it.
    pub confidence: MappingConfidence,
    /// The identities that were correlated, as the sources said them.
    pub left: ExternalIdentity,
    /// The identity that was correlated with it, as the source said it.
    pub right: ExternalIdentity,
    /// What the correlation rested on: the rule and its version, the
    /// digests, or the names this version does not read.
    pub basis: CorrelationBasis,
    /// Why the correlation says what it says.
    pub reason: String,
}

impl Correlation {
    /// Whether the correlation may be used as a verdict.
    pub fn is_verdict(&self) -> bool {
        self.same && self.confidence.is_verdict()
    }
}

/// Why a string is not a PURL this version reads.
///
/// A PURL that cannot be read is an **unsupported identity**: the
/// correlation says so and stops. The parser never truncates a name into
/// something it is not, and never invents a namespace or a version to make
/// a name readable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PurlError {
    /// The string does not start with the `pkg` scheme.
    #[error("the string is not a package URL, the scheme `pkg` is missing: {0}")]
    MissingScheme(String),
    /// There is no type after the scheme.
    #[error("the package URL has no type: {0}")]
    MissingType(String),
    /// There is no name after the type and the namespace.
    #[error("the package URL has no name: {0}")]
    MissingName(String),
    /// The name ends with an `@` and nothing follows it.
    #[error("the package URL has an empty version: {0}")]
    EmptyVersion(String),
    /// A namespace segment between two slashes is empty.
    #[error("the package URL has an empty namespace segment: {0}")]
    EmptyNamespaceSegment(String),
    /// The type requires a namespace and the string carries none.
    #[error("the type of this package URL requires a namespace: {0}")]
    NamespaceRequired(String),
    /// The type has no namespace and the string carries one.
    #[error("the type of this package URL has no namespace, and the string carries one: {0}")]
    NamespaceNotAllowed(String),
    /// A qualifier has no `=`, or the same key says two different things.
    #[error("the package URL has an unusable qualifier: {0}")]
    InvalidQualifier(String),
    /// A qualifier key is not the word the specification allows.
    #[error("the package URL has an invalid qualifier key: {0}")]
    InvalidQualifierKey(String),
    /// A subpath segment is empty, or is `.` or `..`.
    #[error("the package URL has an unusable subpath segment: {0}")]
    InvalidSubpathSegment(String),
    /// A percent escape does not decode into text.
    #[error("the package URL has a percent escape that is not text: {0}")]
    InvalidPercentEncoding(String),
}

/// The canonical form of a PURL, for comparison.
///
/// The Package URL specification (ECMA-427) says what a PURL is: a scheme,
/// a type, a namespace, a name and a version, with the qualifiers and the
/// subpath. The type definitions of the known ecosystems say how each part
/// is read:
///
/// - **pypi** has no namespace, and its name is normalized the way PEP 503
///   says: the case is folded, and every run of `-`, `_` or `.` becomes one
///   `-`.
/// - **npm** keeps the case of its scope and of its name --old packages with
///   uppercase letters exist-- and the `@` of a scope is always
///   percent-encoded in the canonical form.
/// - **maven** names a group id and an artifact id, both case sensitive; the
///   group may arrive as several namespace segments.
/// - **golang** and **deb** lowercase their namespace and their name.
/// - **rpm** lowercases its namespace and keeps the case of its name.
/// - Any other type is read by the general rule: the case of the namespace
///   and of the name is kept, and nothing is folded.
///
/// The qualifiers are sorted by key, and a qualifier with an empty value is
/// read as an absent one. The subpath is kept as the meaning it carries.
/// Nothing else is dropped: two PURLs that differ in a qualifier or in a
/// subpath are two things.
///
/// The version of the rule is part of the projection, because a different
/// rule is a different reading of the same document.
pub const PURL_CANONICALIZATION_VERSION: &str = "purl/2.0.0";

/// A PURL read by the rule, with the canonical form it is compared by.
///
/// The projection is **versioned**: it carries the version of the rule that
/// produced the canonical form, so a change of rule is a new reading of the
/// same names, and the correspondences may be recalculated without
/// rewriting what the sources said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurlProjection {
    /// The version of the rule that produced the canonical form.
    pub rule_version: &'static str,
    /// The canonical form the two PURLs are compared by.
    pub canonical: String,
    /// The type, lowercased.
    pub kind: String,
    /// The namespace segments, as the rule of the type leaves them.
    pub namespace: Vec<String>,
    /// The name, as the rule of the type leaves it.
    pub name: String,
    /// The version, when the PURL carried one.
    pub version: Option<String>,
    /// The qualifiers that carry a value, sorted by key.
    pub qualifiers: BTreeMap<String, String>,
    /// The subpath segments, when the PURL carried a subpath.
    pub subpath: Vec<String>,
}

/// Reads a PURL with the grammar of its ecosystem.
///
/// The result is the projection the correlations compare: the canonical
/// form, the parts the PURL was read into, and the version of the rule that
/// read it. A string that is not a PURL this version reads comes back with
/// the reason, and nothing is guessed about what it could have been.
pub fn read_purl(purl: &str) -> Result<PurlProjection, PurlError> {
    let rest = purl
        .strip_prefix("pkg:")
        .ok_or_else(|| PurlError::MissingScheme(purl.to_string()))?;
    // Parsers accept extra slashes after the scheme.
    let rest = rest.trim_start_matches('/');

    // The subpath starts at the first `#`, and the qualifiers at the first
    // `?` before it. Nothing after those marks is part of the name.
    let (rest, subpath) = match rest.split_once('#') {
        Some((rest, subpath)) => (rest, Some(subpath)),
        None => (rest, None),
    };
    let (rest, qualifiers) = match rest.split_once('?') {
        Some((rest, qualifiers)) => (rest, Some(qualifiers)),
        None => (rest, None),
    };

    let (kind, body) = match rest.split_once('/') {
        Some((kind, body)) => (kind, body),
        None => (rest, ""),
    };
    if kind.is_empty() {
        return Err(PurlError::MissingType(purl.to_string()));
    }
    let kind = kind.to_lowercase();

    // The leading and trailing slashes of the namespace and of the name are
    // not significant; a slash between two segments is.
    let body = body.trim_matches('/');
    let mut segments: Vec<&str> = body.split('/').collect();
    if segments.iter().all(|segment| segment.is_empty()) {
        return Err(PurlError::MissingName(purl.to_string()));
    }
    let empty_segment = segments[..segments.len() - 1].iter().any(|s| s.is_empty());
    if empty_segment {
        return Err(PurlError::EmptyNamespaceSegment(purl.to_string()));
    }
    let name_segment = segments.pop().unwrap_or_default();

    // The version starts at the last `@` of the name: an `@` before a slash
    // is the `@` of a scope, and the version is the end of the name.
    let (raw_name, raw_version) = match name_segment.rsplit_once('@') {
        Some((_, "")) => return Err(PurlError::EmptyVersion(purl.to_string())),
        Some((name, version)) => (name, Some(version)),
        None => (name_segment, None),
    };

    let decode =
        |component: &str| -> Result<String, PurlError> {
            percent_decode(component)
                .ok_or_else(|| PurlError::InvalidPercentEncoding(purl.to_string()))
        };

    let mut namespace: Vec<String> = Vec::with_capacity(segments.len());
    for segment in &segments {
        namespace.push(decode(segment)?);
    }
    let mut name = decode(raw_name)?;
    let version = match raw_version {
        Some(raw_version) => Some(decode(raw_version)?),
        None => None,
    };

    let mut qualifiers_read: BTreeMap<String, String> = BTreeMap::new();
    if let Some(raw_qualifiers) = qualifiers.filter(|raw| !raw.is_empty()) {
        for pair in raw_qualifiers.split('&') {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| PurlError::InvalidQualifier(purl.to_string()))?;
            let key = key.to_lowercase();
            let is_valid_key = key.starts_with(|c: char| c.is_ascii_alphabetic())
                && key
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'));
            if !is_valid_key {
                return Err(PurlError::InvalidQualifierKey(purl.to_string()));
            }
            let value = decode(value)?;
            if value.is_empty() {
                // A qualifier with an empty value is read as an absent one.
                continue;
            }
            match qualifiers_read.get(&key) {
                Some(previous) if previous != &value => {
                    return Err(PurlError::InvalidQualifier(purl.to_string()));
                }
                Some(_) => {}
                None => {
                    qualifiers_read.insert(key, value);
                }
            }
        }
    }

    let mut subpath_segments: Vec<String> = Vec::new();
    if let Some(raw_subpath) = subpath {
        for segment in raw_subpath.trim_matches('/').split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(PurlError::InvalidSubpathSegment(purl.to_string()));
            }
            subpath_segments.push(decode(segment)?);
        }
    }

    // The rule of the ecosystem, over the parts as they were decoded.
    match kind.as_str() {
        // PyPI has no namespace, and PEP 503 folds the case and the runs of
        // `-`, `_` and `.` of the name into one dash.
        "pypi" => {
            if !namespace.is_empty() {
                return Err(PurlError::NamespaceNotAllowed(purl.to_string()));
            }
            let normalized = normalize_pypi_name(&name);
            name = normalized;
        }
        // A Go module path and a Debian package are lowercase by the rule of
        // their ecosystem, and both name a namespace.
        "golang" | "deb" => {
            if namespace.is_empty() {
                return Err(PurlError::NamespaceRequired(purl.to_string()));
            }
            namespace = namespace.iter().map(|s| s.to_lowercase()).collect();
            name = name.to_lowercase();
        }
        // An RPM names its vendor in lowercase and keeps the case of the
        // name: RPM names are case sensitive.
        "rpm" => {
            if namespace.is_empty() {
                return Err(PurlError::NamespaceRequired(purl.to_string()));
            }
            namespace = namespace.iter().map(|s| s.to_lowercase()).collect();
        }
        // A Maven artifact names its group, and the group id and the
        // artifact id are case sensitive.
        "maven" => {
            if namespace.is_empty() {
                return Err(PurlError::NamespaceRequired(purl.to_string()));
            }
        }
        // Every other type is read by the general rule: nothing is folded.
        _ => {}
    }

    let mut canonical = format!("pkg:{kind}");
    for segment in &namespace {
        canonical.push('/');
        canonical.push_str(&percent_encode(segment));
    }
    canonical.push('/');
    canonical.push_str(&percent_encode(&name));
    if let Some(version) = &version {
        canonical.push('@');
        canonical.push_str(&percent_encode(version));
    }
    if !qualifiers_read.is_empty() {
        canonical.push('?');
        let pairs: Vec<String> = qualifiers_read
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect();
        canonical.push_str(&pairs.join("&"));
    }
    if !subpath_segments.is_empty() {
        canonical.push('#');
        let segments: Vec<String> = subpath_segments
            .iter()
            .map(|segment| percent_encode(segment))
            .collect();
        canonical.push_str(&segments.join("/"));
    }

    Ok(PurlProjection {
        rule_version: PURL_CANONICALIZATION_VERSION,
        canonical,
        kind,
        namespace,
        name,
        version,
        qualifiers: qualifiers_read,
        subpath: subpath_segments,
    })
}

/// The canonical form of a PURL, when this version reads it.
///
/// This is the short form of [`read_purl`]: the canonical string, or
/// nothing when the string is not a PURL. A caller that has to say WHY a
/// name is unsupported reads [`read_purl`] and its error instead.
pub fn canonicalize_purl(purl: &str) -> Option<String> {
    read_purl(purl).ok().map(|projection| projection.canonical)
}

/// Decodes the percent escapes of one component into text.
///
/// A `+` is a plus and nothing more: the purl encoding is the one of
/// RFC 3986, not the one of a form.
fn percent_decode(component: &str) -> Option<String> {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = component.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                decoded.push(high * 16 + low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

/// Encodes the characters that would be read as separators of the PURL.
///
/// The characters the specification never encodes stay as they are, and so
/// does every character outside the separator set; the form is
/// deterministic either way.
fn percent_encode(component: &str) -> String {
    let mut encoded = String::with_capacity(component.len());
    for character in component.chars() {
        match character {
            '%' | '/' | '@' | '?' | '#' | ' ' => {
                let mut buffer = [0u8; 4];
                for byte in character.encode_utf8(&mut buffer).as_bytes() {
                    encoded.push_str(&format!("%{byte:02X}"));
                }
            }
            other => encoded.push(other),
        }
    }
    encoded
}

/// Folds a PyPI name the way PEP 503 says: every run of `-`, `_` or `.`
/// becomes one `-`, and the letters become lowercase.
fn normalize_pypi_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut in_run = false;
    for character in name.chars() {
        if matches!(character, '-' | '_' | '.') {
            if !in_run {
                normalized.push('-');
                in_run = true;
            }
        } else {
            in_run = false;
            normalized.push(character);
        }
    }
    normalized.to_lowercase()
}

/// Correlates the identity of a component of an inventory with an identity
/// of an artefact.
///
/// The two names come from different worlds: the inventory says
/// `pkg:maven/org.example/lib-a@1.2.3` and the registry says
/// `sha256:9f86d0...`. The correlation asks whether they can be the same
/// thing, and answers with the confidence it has.
///
/// - Two PURLs that canonicalize to the same thing are a **deterministic**
///   mapping: the rule produced it and the rule is versioned.
/// - A PURL and a digest are not comparable by rule: the correlation says
///   so, and says that a mapping between them would be a **hint**.
/// - Two things that could both match are **ambiguous**, and the
///   correlation stops there.
pub fn correlate_identities(
    left: &ExternalIdentity,
    right: &ExternalIdentity,
) -> Result<Correlation, CorrelationError> {
    if left.namespace != right.namespace {
        return Err(CorrelationError::DifferentNamespaces {
            left: left.namespace.to_string(),
            right: right.namespace.to_string(),
        });
    }

    // The confidence of the mapping is never better than the confidence of
    // its weakest side, and never better than `deterministic`: a
    // correlation relates two names that came from two places, and a rule
    // that relates them is not an assertion by a document. Correlating a
    // confirmed name with an unconfirmed hint leaves a hint.
    let confidence = if left.confidence >= MappingConfidence::Deterministic
        && right.confidence >= MappingConfidence::Deterministic
    {
        MappingConfidence::Deterministic
    } else {
        left.confidence.min(right.confidence)
    };

    match (&left.namespace, &left.value, &right.value) {
        (IdentityNamespace::Purl, left_purl, right_purl) => {
            let left_read = read_purl(left_purl);
            let right_read = read_purl(right_purl);

            match (left_read, right_read) {
                (Ok(left_projection), Ok(right_projection)) => {
                    let basis = CorrelationBasis::CanonicalRule {
                        rule: PURL_CANONICALIZATION_VERSION.to_string(),
                    };
                    if left_projection.canonical == right_projection.canonical {
                        Ok(Correlation {
                            same: true,
                            confidence,
                            left: left.clone(),
                            right: right.clone(),
                            basis,
                            reason: format!(
                                "both names canonicalize to {} under the rule {PURL_CANONICALIZATION_VERSION}",
                                left_projection.canonical
                            ),
                        })
                    } else {
                        Ok(Correlation {
                            same: false,
                            confidence,
                            left: left.clone(),
                            right: right.clone(),
                            basis,
                            reason: "the two names canonicalize to different things".to_string(),
                        })
                    }
                }
                (left_outcome, right_outcome) => {
                    let mut reasons: Vec<String> = Vec::new();
                    if let Err(error) = left_outcome {
                        reasons.push(format!("{left_purl}: {error}"));
                    }
                    if let Err(error) = right_outcome {
                        reasons.push(format!("{right_purl}: {error}"));
                    }
                    let reason = format!(
                        "this version does not read one of the names as a PURL, and the mapping stays unsupported: {}",
                        reasons.join("; ")
                    );
                    Ok(Correlation {
                        same: false,
                        confidence: MappingConfidence::Unconfirmed,
                        left: left.clone(),
                        right: right.clone(),
                        basis: CorrelationBasis::UnsupportedIdentity {
                            reasons: reasons.clone(),
                        },
                        reason,
                    })
                }
            }
        }
        (IdentityNamespace::ContentDigest, left_digest, right_digest) => {
            if left_digest == right_digest {
                Ok(Correlation {
                    same: true,
                    confidence,
                    left: left.clone(),
                    right: right.clone(),
                    basis: CorrelationBasis::Digest,
                    reason: "the two names are the same digest".to_string(),
                })
            } else {
                Ok(Correlation {
                    same: false,
                    confidence,
                    left: left.clone(),
                    right: right.clone(),
                    basis: CorrelationBasis::Digest,
                    reason: "the two names are different digests".to_string(),
                })
            }
        }
        (namespace, _, _) => Err(CorrelationError::NotComparable(format!(
            "the namespace {namespace} has no rule that relates two of its names"
        ))),
    }
}

/// The components of an inventory that a given artefact may be.
///
/// The correlation is done **by the identities the document gives**, and
/// the confidence of each answer is kept. A component that cannot be
/// correlated with certainty comes back with the confidence that says so,
/// and a caller that needs a verdict has to ask for one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrelatedComponent {
    /// The reference of the component in the document.
    pub reference: String,
    /// The name of the component.
    pub name: String,
    /// The identities of the component.
    pub identities: Vec<ExternalIdentity>,
    /// The correlation of the component with the artefact, when there is one.
    pub correlation: Option<Correlation>,
}

impl CorrelatedComponent {
    /// Whether the component may be used as a verdict about the artefact.
    ///
    /// This is the line that keeps an ambiguous merge from satisfying a
    /// trust requirement: without a correlation, and without one that is
    /// certain, the component is a hint.
    pub fn is_verdict(&self) -> bool {
        self.correlation
            .as_ref()
            .is_some_and(Correlation::is_verdict)
    }
}

/// Correlates the components of an inventory with the identities of an
/// artefact.
///
/// The artefact is named by its own identities --the digest the registry
/// gave, the coordinates the build gave-- and every component of the
/// inventory is compared with them. The result keeps the confidence of
/// each comparison, so that the caller can tell a component that was
/// correlated with certainty from one that merely looks like the artefact.
pub fn correlate_inventory(
    inventory: &Sbom,
    artifact: &[ExternalIdentity],
) -> Vec<CorrelatedComponent> {
    inventory
        .components
        .iter()
        .map(|component| {
            let correlation = component
                .identities
                .iter()
                .filter_map(|component_identity| {
                    artifact
                        .iter()
                        .filter_map(|artifact_identity| {
                            correlate_identities(component_identity, artifact_identity).ok()
                        })
                        .find(|correlation| correlation.same)
                })
                .next();

            CorrelatedComponent {
                reference: component.reference.clone(),
                name: component.name.clone(),
                identities: component.identities.clone(),
                correlation,
            }
        })
        .collect()
}

/// The identity of a component by its digest, when the document gave one.
///
/// The lookup is by the digest the document carries, and it is the reason
/// an inventory and a registry can be joined without guessing.
pub fn component_by_digest<'a>(
    inventory: &'a Sbom,
    digest: &ContentDigest,
) -> Option<&'a crate::domain::standards::sbom::SbomComponent> {
    inventory.components.iter().find(|component| {
        component
            .identities
            .iter()
            .any(|identity| identity.value == digest.to_string())
    })
}

/// The identities of an artefact, gathered from the places that named it.
///
/// Every source that named the artefact contributes its identities, and
/// the identities that two sources agree on are the ones that were
/// confirmed. The ones that only one source says are hints, and they are
/// marked as such.
pub fn gather_identities(sources: &[BTreeMap<IdentityNamespace, String>]) -> Vec<ExternalIdentity> {
    let mut identities: Vec<ExternalIdentity> = Vec::new();

    for source in sources {
        for (namespace, value) in source {
            let known = identities
                .iter()
                .any(|identity| identity.namespace == *namespace && identity.value == *value);
            if known {
                continue;
            }

            // A name that more than one source agrees on was confirmed; a
            // name that only one source has is a hint.
            let sources_that_say = sources
                .iter()
                .filter(|other| other.get(namespace) == Some(value))
                .count();

            identities.push(ExternalIdentity {
                namespace: namespace.clone(),
                value: value.clone(),
                confidence: if sources_that_say > 1 {
                    MappingConfidence::Confirmed
                } else {
                    MappingConfidence::Unconfirmed
                },
                source_evidence: None,
                canonicalization_version:
                    crate::domain::standards::identity::CANONICALIZATION_VERSION.to_string(),
                valid_from: None,
                valid_to: None,
            });
        }
    }

    identities
}

#[cfg(test)]
mod tests {
    use super::*;

    fn purl(value: &str) -> ExternalIdentity {
        ExternalIdentity::confirmed(IdentityNamespace::Purl, value, "ev-1")
    }

    #[test]
    fn two_spellings_of_the_same_purl_are_the_same_thing() {
        let one = purl("pkg://maven/org.example/lib-a@1.2.3");
        let other = purl("pkg:maven/org.example/lib-a@1.2.3");
        let correlation = correlate_identities(&one, &other).expect("the correlation");
        assert!(correlation.same);
        assert!(correlation.is_verdict());
        assert_eq!(
            correlation.basis,
            CorrelationBasis::CanonicalRule {
                rule: PURL_CANONICALIZATION_VERSION.to_string()
            }
        );
    }

    #[test]
    fn maven_coordinates_that_differ_in_case_are_not_the_same_thing() {
        // Maven group ids and artifact ids are case sensitive: the case of
        // the spelling is a difference the rule does not fold.
        let one = purl("pkg:Maven/Org.Example/Lib-A@1.2.3");
        let other = purl("pkg:maven/org.example/lib-a@1.2.3");
        let correlation = correlate_identities(&one, &other).expect("the correlation");
        assert!(!correlation.same);
        assert!(!correlation.is_verdict());
    }

    #[test]
    fn two_different_purls_are_not_the_same_thing() {
        let one = purl("pkg:maven/org.example/lib-a@1.2.3");
        let other = purl("pkg:maven/org.example/lib-a@1.2.4");
        let correlation = correlate_identities(&one, &other).expect("the correlation");
        assert!(!correlation.same);
    }

    #[test]
    fn a_purl_and_a_digest_cannot_be_correlated_by_rule() {
        let one = purl("pkg:maven/org.example/lib-a@1.2.3");
        let other =
            ExternalIdentity::confirmed(IdentityNamespace::ContentDigest, "sha256:abc", "ev-1");
        let error = correlate_identities(&one, &other).expect_err("the namespaces differ");
        assert!(matches!(
            error,
            CorrelationError::DifferentNamespaces { .. }
        ));
    }
}
