//! The documents of the packslip profile: `release/v1` and `releases/v1`.
//!
//! The profile is written down at <https://packslip.dev/release/v1/> and
//! the two documents are the ones a consumer reads:
//!
//! - a **release** (`release/v1`) says what a version is: the project, the
//!   version, when it was published, and the artifacts that carry it, with
//!   their size and their format;
//! - a **release list** (`releases/v1`) says which versions a project has,
//!   and points at the release document of each.
//!
//! Both travel inside a **sigstore bundle** with a DSSE envelope: the
//! signature is over the pre-authentication encoding of the payload, and
//! the bundle carries the public point it verifies under, so a consumer
//! needs no service to re-check it.
//!
//! The bundles this module writes carry **no transparency-log entry**: Hodei
//! does not run a log, and a document it signs is signed by Hodei and not
//! by a log. A consumer that requires log evidence refuses such a
//! document; one that does not, reads it. That difference is stated where
//! the decision is made, and not hidden in a format.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

use super::keys::{KeyError, PublicKey, SecretKey};

/// The media type of the bundle of this profile.
pub const MEDIA_TYPE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";

/// The type of the payload of the envelope: an in-toto statement.
pub const PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";

/// The type of the statement of a release.
pub const STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";

/// The predicate of a release document.
pub const RELEASE_PREDICATE: &str = "https://packslip.dev/release/v1";

/// The predicate of a release list.
pub const RELEASES_PREDICATE: &str = "https://packslip.dev/releases/v1";

/// Why a document cannot be read, or does not hold.
#[derive(Debug, thiserror::Error)]
pub enum DocumentError {
    /// The bundle is not a sigstore bundle of this profile.
    #[error("the bundle is malformed: {0}")]
    Malformed(String),
    /// The envelope carries no readable payload.
    #[error("the envelope carries no readable payload: {0}")]
    Payload(String),
    /// The signature does not hold under the pinned key.
    #[error("the signature does not verify with the pinned key {0}")]
    BadSignature(String),
    /// The document declares a signer and the key is another one.
    #[error("the document declares the signer {declared}, and the key is {actual}")]
    SignerMismatch {
        /// The signer the document names.
        declared: String,
        /// The signer of the key that was used.
        actual: String,
    },
    /// A key could not be read.
    #[error(transparent)]
    Key(#[from] KeyError),
}

/// The digest of a subject: SHA-256 in lowercase hexadecimal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Digest {
    /// The SHA-256 of the subject.
    pub sha256: String,
}

/// One subject of a statement: a name and the digest of its bytes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Subject {
    /// The name of the subject: the URL of the bundle, for a release list.
    pub name: String,
    /// The digest of the bytes the name points at.
    pub digest: Digest,
}

/// Who signed a document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    /// The scheme of the signature: `sigstore-key` for a long-lived key.
    pub scheme: String,
    /// The key id, in uppercase hexadecimal.
    pub key_id: String,
}

impl Identity {
    /// The identity of a key of this profile.
    pub fn of_key(key: &PublicKey) -> Self {
        Self {
            scheme: "sigstore-key".to_string(),
            key_id: key.key_id_hex(),
        }
    }
}

/// One artifact of a release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifact {
    /// The name of the file.
    pub name: String,
    /// The operating system the artifact runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// The architecture the artifact runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// The C library the artifact needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libc: Option<String>,
    /// The variant, when the release carries more than one build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// The size of the artifact, in bytes.
    pub size: u64,
    /// Where the artifact is downloaded from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The format of the artifact: `tar.gz`, `raw`, and the rest.
    pub format: Option<String>,
    /// The executables the artifact carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bin: Vec<serde_json::Value>,
}

/// The predicate of a release document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Release {
    /// The project the release belongs to.
    pub project: String,
    /// The version of the release, in semver.
    pub version: String,
    /// When the release was published, in RFC 3339, in UTC.
    pub published_at: String,
    /// The artifacts of the release.
    pub artifacts: Vec<Artifact>,
    /// Who signed the release.
    pub identity: Identity,
}

/// One version of a release list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseRef {
    /// The version, in semver.
    pub version: String,
    /// When the version was published, in RFC 3339, in UTC.
    pub published_at: String,
    /// Where the release document of the version is.
    pub packslip: String,
    /// `yanked` when the publisher withdrew the version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Why the version was withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
}

/// The predicate of a release list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseList {
    /// The project the list is about.
    pub project: String,
    /// When the list was produced, in RFC 3339, in UTC.
    pub generated_at: String,
    /// After this the list is stale, in RFC 3339, in UTC.
    pub expires_at: String,
    /// The sequence of the list: it never goes back.
    pub sequence: u64,
    /// Who signed the list.
    pub identity: Identity,
    /// The version the publisher recommends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// The versions of the list.
    pub releases: Vec<ReleaseRef>,
}

/// An in-toto statement: the envelope of the payload of a bundle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Statement<P> {
    /// The type of the statement.
    #[serde(rename = "_type")]
    pub kind: String,
    /// What the statement is about.
    pub subject: Vec<Subject>,
    /// The type of the predicate.
    #[serde(rename = "predicateType")]
    pub predicate_type: String,
    /// The predicate itself.
    pub predicate: P,
}

/// The pre-authentication encoding of a payload: the bytes a DSSE
/// signature covers.
///
/// `DSSEv1 <len(type)> <type> <len(payload)> <payload>`, where the lengths
/// are the byte lengths. It is the encoding of the specification and not a
/// digest of it: the signature covers the encoding, so a consumer and a
/// producer that compute it differently do not verify each other.
pub fn pae(payload_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + payload_type.len() + 32);
    out.extend_from_slice(b"DSSEv1 ");
    out.extend_from_slice(payload_type.len().to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(payload_type.as_bytes());
    out.push(b' ');
    out.extend_from_slice(payload.len().to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(payload);
    out
}

/// Signs a statement into a sigstore bundle, and returns its bytes.
///
/// The bundle carries the public point it verifies under, as the `hint`
/// the convention of the format asks for, and no transparency-log entry:
/// Hodei signs as Hodei, and a log it does not run cannot vouch for it.
pub fn sign(secret: &SecretKey, statement: &serde_json::Value) -> Vec<u8> {
    let payload = serde_json::to_vec(statement).expect("a statement serialises");
    let signature = secret.sign(&pae(PAYLOAD_TYPE, &payload));
    let public = secret.public_key();
    let bundle = serde_json::json!({
        "mediaType": MEDIA_TYPE,
        "verificationMaterial": {
            "publicKey": { "hint": public.hint() },
        },
        "dsseEnvelope": {
            "payloadType": PAYLOAD_TYPE,
            "payload": BASE64.encode(&payload),
            "signatures": [{
                "keyid": secret.key_id_hex(),
                "sig": BASE64.encode(&signature),
            }],
        },
    });
    serde_json::to_vec(&bundle).expect("a bundle serialises")
}

/// The payload of a bundle, read without verifying it.
pub fn read(bundle: &[u8]) -> Result<serde_json::Value, DocumentError> {
    let document: serde_json::Value = serde_json::from_slice(bundle)
        .map_err(|error| DocumentError::Malformed(error.to_string()))?;
    let envelope = document
        .get("dsseEnvelope")
        .ok_or_else(|| DocumentError::Malformed("the bundle carries no envelope".to_string()))?;
    let payload_type = envelope
        .get("payloadType")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if payload_type != PAYLOAD_TYPE {
        return Err(DocumentError::Malformed(format!(
            "the envelope carries the payload type {payload_type}, and not {PAYLOAD_TYPE}"
        )));
    }
    let payload = envelope
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| DocumentError::Payload("the envelope carries no payload".to_string()))?;
    let bytes = BASE64
        .decode(payload)
        .map_err(|error| DocumentError::Payload(error.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|error| DocumentError::Payload(error.to_string()))
}

/// The parts of a signature: the statement it signs, the bytes the
/// signature covers, and the signature itself.
type SignatureParts = (Vec<u8>, Vec<u8>, Vec<u8>);

/// The signature of a bundle, and the payload it covers.
fn the_signature(bundle: &[u8]) -> Result<SignatureParts, DocumentError> {
    let document: serde_json::Value = serde_json::from_slice(bundle)
        .map_err(|error| DocumentError::Malformed(error.to_string()))?;
    let envelope = document
        .get("dsseEnvelope")
        .ok_or_else(|| DocumentError::Malformed("the bundle carries no envelope".to_string()))?;
    let payload_type = envelope
        .get("payloadType")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let payload = envelope
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| DocumentError::Payload("the envelope carries no payload".to_string()))?;
    let statement = BASE64
        .decode(payload)
        .map_err(|error| DocumentError::Payload(error.to_string()))?;
    let signatures = envelope
        .get("signatures")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| DocumentError::Malformed("the envelope carries no signature".to_string()))?;
    let signature = signatures
        .first()
        .and_then(|entry| entry.get("sig"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| DocumentError::Malformed("the envelope carries no signature".to_string()))?;
    let bytes = BASE64
        .decode(signature)
        .map_err(|error| DocumentError::Malformed(error.to_string()))?;
    let signed = pae(payload_type, &statement);
    Ok((statement, signed, bytes))
}

/// Verifies a bundle against a pinned key, and returns its statement.
///
/// The signature is checked over the pre-authentication encoding of the
/// payload, and the signer the document declares is checked against the
/// key: a document that says it was signed by another key is refused even
/// when the bytes verify under the pinned one.
pub fn verify(bundle: &[u8], key: &PublicKey) -> Result<serde_json::Value, DocumentError> {
    let (payload, signed, signature) = the_signature(bundle)?;
    if !key.verifies(&signed, &signature) {
        return Err(DocumentError::BadSignature(key.key_id_hex()));
    }
    let statement: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|error| DocumentError::Payload(error.to_string()))?;
    if let Some(declared) = statement
        .get("predicate")
        .and_then(|predicate| predicate.get("identity"))
        .and_then(|identity| identity.get("key_id"))
        .and_then(serde_json::Value::as_str)
        && !declared.eq_ignore_ascii_case(&key.key_id_hex())
    {
        return Err(DocumentError::SignerMismatch {
            declared: declared.to_string(),
            actual: key.key_id_hex(),
        });
    }
    Ok(statement)
}

/// The statement of a release document.
pub fn the_release_statement(release: &Release, subjects: Vec<Subject>) -> serde_json::Value {
    serde_json::to_value(Statement {
        kind: STATEMENT_TYPE.to_string(),
        subject: subjects,
        predicate_type: RELEASE_PREDICATE.to_string(),
        predicate: release.clone(),
    })
    .expect("a release statement serialises")
}

/// The statement of a release list.
pub fn the_release_list_statement(list: &ReleaseList, subjects: Vec<Subject>) -> serde_json::Value {
    serde_json::to_value(Statement {
        kind: STATEMENT_TYPE.to_string(),
        subject: subjects,
        predicate_type: RELEASES_PREDICATE.to_string(),
        predicate: list.clone(),
    })
    .expect("a release list statement serialises")
}

/// The release a release document carries.
pub fn the_release(statement: &serde_json::Value) -> Result<Release, DocumentError> {
    if statement
        .get("predicateType")
        .and_then(serde_json::Value::as_str)
        != Some(RELEASE_PREDICATE)
    {
        return Err(DocumentError::Malformed(
            "the document is not a release document".to_string(),
        ));
    }
    let predicate = statement
        .get("predicate")
        .ok_or_else(|| DocumentError::Malformed("the document carries no predicate".to_string()))?;
    serde_json::from_value(predicate.clone())
        .map_err(|error| DocumentError::Malformed(error.to_string()))
}

/// The subjects of a statement.
pub fn the_subjects(statement: &serde_json::Value) -> Vec<Subject> {
    statement
        .get("subject")
        .and_then(serde_json::Value::as_array)
        .map(|subjects| {
            subjects
                .iter()
                .filter_map(|subject| serde_json::from_value(subject.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packslip::keys::SecretKey;
    use sha2::Digest as _;

    const SEED: [u8; 32] = [9u8; 32];

    fn a_key() -> (SecretKey, PublicKey) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&SEED);
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&sha2::Sha256::digest(signing.verifying_key().as_bytes())[..8]);
        let public = PublicKey::of(key_id, signing.verifying_key());
        let secret = SecretKey::from_seed(SEED, &public).expect("the pair");
        (secret, public)
    }

    fn a_list() -> ReleaseList {
        ReleaseList {
            project: "mytool.example.com".to_string(),
            generated_at: "2026-12-03T10:00:00Z".to_string(),
            expires_at: "2026-12-04T10:00:00Z".to_string(),
            sequence: 1,
            identity: Identity::of_key(&a_key().1),
            latest: Some("1.0.0".to_string()),
            releases: vec![ReleaseRef {
                version: "1.0.0".to_string(),
                published_at: "2026-12-03T09:00:00Z".to_string(),
                packslip: "https://mytool.example.com/repository/p/packslip/mytool.example.com/1.0.0/packslip.sigstore.json".to_string(),
                status: None,
                status_reason: None,
            }],
        }
    }

    #[test]
    fn a_signed_list_verifies_under_the_key_that_signed_it() {
        let (secret, public) = a_key();
        let subjects = vec![Subject {
            name: a_list().releases[0].packslip.clone(),
            digest: Digest {
                sha256: "0".repeat(64),
            },
        }];
        let statement = the_release_list_statement(&a_list(), subjects);
        let bundle = sign(&secret, &statement);
        let read_back = verify(&bundle, &public).expect("the bundle verifies");
        assert_eq!(read_back, statement);
    }

    #[test]
    fn a_bundle_signed_by_another_key_is_refused() {
        let (secret, _) = a_key();
        let (_, other_public) = {
            let signing = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let mut key_id = [0u8; 8];
            key_id.copy_from_slice(&sha2::Sha256::digest(signing.verifying_key().as_bytes())[..8]);
            ((), PublicKey::of(key_id, signing.verifying_key()))
        };
        let statement = the_release_list_statement(&a_list(), Vec::new());
        let bundle = sign(&secret, &statement);
        assert!(matches!(
            verify(&bundle, &other_public),
            Err(DocumentError::BadSignature(_))
        ));
    }

    #[test]
    fn a_document_that_declares_another_signer_is_refused() {
        let (secret, public) = a_key();
        let mut list = a_list();
        list.identity.key_id = "0011223344556677".to_string();
        let statement = the_release_list_statement(&list, Vec::new());
        let bundle = sign(&secret, &statement);
        assert!(matches!(
            verify(&bundle, &public),
            Err(DocumentError::SignerMismatch { .. })
        ));
    }

    #[test]
    fn the_pre_authentication_encoding_is_the_one_of_the_specification() {
        assert_eq!(
            pae("http://example.com/HelloWorld", b"hello world"),
            b"DSSEv1 29 http://example.com/HelloWorld 11 hello world".to_vec()
        );
    }
}
