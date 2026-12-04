//! The keys of the packslip profile.
//!
//! A packslip document is signed with an Ed25519 key in the **minisign**
//! format, and the format is the one the reference tooling writes:
//!
//! - the public key is a 42-byte blob — `Ed`, the 8-byte key id and the
//!   32-byte point — in base64, under an `untrusted comment:` line;
//! - the secret key is the 32-byte seed in hex.
//!
//! `packslip keygen` writes exactly these two files, and so does
//! `minisign`, and the consumer of the profile reads them with the same
//! reader. Nothing here invents a format of its own.
//!
//! The keys live in the **configuration** of the deployment and never in
//! the repository: a key in a repository is a key in every clone of it,
//! and this profile is about saying who signed something, not about
//! shipping the ability to sign.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use sha2::Digest as _;

/// The prefix of a minisign public key blob.
const MINISIGN_PREFIX: &[u8] = b"Ed";

/// The DER prefix of an Ed25519 SubjectPublicKeyInfo.
///
/// The `hint` of a sigstore bundle is the digest of **this** structure and
/// not of the raw point, so the prefix is part of the convention and not a
/// detail: a hint computed over the bare point would not be recognised.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Why a key cannot be read, or does not go with its pair.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum KeyError {
    /// The public key file is not a minisign public key.
    #[error("the public key file is malformed: {0}")]
    MalformedPublic(String),
    /// The secret key file is not a seed.
    #[error("the secret key file is malformed: {0}")]
    MalformedSecret(String),
    /// The seed does not derive the configured public key.
    #[error("the secret key does not match the public key it is paired with")]
    Mismatch,
    /// The file cannot be read.
    #[error("the key file cannot be read: {0}")]
    Io(String),
}

/// The public key of a packslip signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey {
    key_id: [u8; 8],
    key: VerifyingKey,
}

impl PublicKey {
    /// Reads a public key from the text of a minisign public key file.
    ///
    /// The file has an `untrusted comment:` line and the base64 blob on
    /// the next one; a bare base64 blob is read as well, because that is
    /// what a pinned key in a tool option looks like.
    pub fn parse(text: &str) -> Result<Self, KeyError> {
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("untrusted comment:"));
        let Some(line) = line else {
            return Err(KeyError::MalformedPublic(
                "the file carries no key".to_string(),
            ));
        };
        let bytes = BASE64
            .decode(line)
            .map_err(|error| KeyError::MalformedPublic(error.to_string()))?;
        if bytes.len() != 42 || &bytes[..2] != MINISIGN_PREFIX {
            return Err(KeyError::MalformedPublic(
                "expected 42 bytes starting with `Ed`".to_string(),
            ));
        }
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&bytes[2..10]);
        let mut point = [0u8; 32];
        point.copy_from_slice(&bytes[10..42]);
        let key = VerifyingKey::from_bytes(&point)
            .map_err(|error| KeyError::MalformedPublic(error.to_string()))?;
        Ok(Self { key_id, key })
    }

    /// Reads a public key from a file.
    pub fn read(path: &str) -> Result<Self, KeyError> {
        let text =
            std::fs::read_to_string(path).map_err(|error| KeyError::Io(error.to_string()))?;
        Self::parse(&text)
    }

    /// The key id, as the minisign tooling prints it: uppercase hex.
    pub fn key_id_hex(&self) -> String {
        format!("{:016X}", u64::from_le_bytes(self.key_id))
    }

    /// The SubjectPublicKeyInfo of the key, DER encoded.
    pub fn spki_der(&self) -> Vec<u8> {
        let mut der = ED25519_SPKI_PREFIX.to_vec();
        der.extend_from_slice(self.key.as_bytes());
        der
    }

    /// The `hint` a sigstore bundle carries for a pinned key: the base64 of
    /// the digest of the DER key.
    pub fn hint(&self) -> String {
        BASE64.encode(sha2::Sha256::digest(self.spki_der()))
    }

    /// A key of the tests, out of the parts of a key.
    #[cfg(test)]
    pub(crate) fn of(key_id: [u8; 8], key: VerifyingKey) -> Self {
        Self { key_id, key }
    }

    /// Whether the two keys are the same key.
    ///
    /// The key id is what the tooling prints, and two keys that carry the
    /// same id are the same key for every consumer of the profile. The
    /// material is compared as well: a key written twice under two ids is
    /// still the same key, and the separation of the identities must not
    /// depend on how the file happened to be written.
    pub fn is_the_same_key(&self, other: &PublicKey) -> bool {
        self.key_id == other.key_id || self.key.as_bytes() == other.key.as_bytes()
    }

    /// Whether the signature holds over the message.
    pub fn verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        let Ok(bytes) = <[u8; 64]>::try_from(signature) else {
            return false;
        };
        let signature = Signature::from_bytes(&bytes);
        self.key.verify(message, &signature).is_ok()
    }
}

/// The secret key of a packslip signer.
#[derive(Clone)]
pub struct SecretKey {
    signing: SigningKey,
    key_id: [u8; 8],
}

impl SecretKey {
    /// The secret key of a seed, paired with the public key it must match.
    ///
    /// The pair is checked, and not assumed: a secret key that does not
    /// derive the configured public key would sign documents that no
    /// consumer could verify against the key it was told to trust.
    pub fn from_seed(seed: [u8; 32], public: &PublicKey) -> Result<Self, KeyError> {
        let signing = SigningKey::from_bytes(&seed);
        if signing.verifying_key().as_bytes() != public.key.as_bytes() {
            return Err(KeyError::Mismatch);
        }
        Ok(Self {
            signing,
            key_id: public.key_id,
        })
    }

    /// Reads the secret key of a seed file, paired with its public key.
    pub fn read(path: &str, public: &PublicKey) -> Result<Self, KeyError> {
        let text =
            std::fs::read_to_string(path).map_err(|error| KeyError::Io(error.to_string()))?;
        let seed = Self::the_seed(&text)?;
        Self::from_seed(seed, public)
    }

    /// The seed of a secret key file: 64 hexadecimal characters.
    fn the_seed(text: &str) -> Result<[u8; 32], KeyError> {
        let hex: String = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(KeyError::MalformedSecret(
                "expected 64 hexadecimal characters".to_string(),
            ));
        }
        let mut seed = [0u8; 32];
        for (index, byte) in seed.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|error| KeyError::MalformedSecret(error.to_string()))?;
        }
        Ok(seed)
    }

    /// The key id, as the minisign tooling prints it.
    pub fn key_id_hex(&self) -> String {
        format!("{:016X}", u64::from_le_bytes(self.key_id))
    }

    /// The public key that goes with this secret key.
    pub fn public_key(&self) -> PublicKey {
        PublicKey {
            key_id: self.key_id,
            key: self.signing.verifying_key(),
        }
    }

    /// The signature over the message.
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.signing.sign(message).to_bytes().to_vec()
    }
}

/// Writes a key pair the way `packslip keygen` writes it, for the tests of
/// the module.
///
/// The secret key is the seed in hexadecimal, and the public key is a
/// minisign blob under an `untrusted comment:` line. The paths of the two
/// files are returned.
#[cfg(test)]
pub(crate) fn write_pair(
    directory: &std::path::Path,
    name: &str,
    seed: [u8; 32],
) -> std::io::Result<(String, String)> {
    let signing = SigningKey::from_bytes(&seed);
    let digest = sha2::Sha256::digest(signing.verifying_key().as_bytes());
    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&digest[..8]);
    let public = PublicKey::of(key_id, signing.verifying_key());
    let mut blob = Vec::from(MINISIGN_PREFIX);
    blob.extend_from_slice(&public.key_id);
    blob.extend_from_slice(public.key.as_bytes());
    let secret_path = directory.join(format!("{name}.key"));
    let public_path = directory.join(format!("{name}.pub"));
    let secret: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
    std::fs::write(&secret_path, format!("{secret}\n"))?;
    std::fs::write(
        &public_path,
        format!(
            "untrusted comment: minisign public key {}\n{}\n",
            public.key_id_hex(),
            BASE64.encode(&blob)
        ),
    )?;
    Ok((
        secret_path.to_string_lossy().into_owned(),
        public_path.to_string_lossy().into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key pair of the laboratory: the seed is a constant of the test and
    /// not a secret of anything.
    const SEED: [u8; 32] = [
        0x70, 0x55, 0xb4, 0xfd, 0xd0, 0xd5, 0xc1, 0x9f, 0xf7, 0x1c, 0x74, 0x2f, 0xd4, 0x0b, 0xe9,
        0x28, 0x98, 0xb2, 0xd5, 0x5d, 0xe0, 0x56, 0xbe, 0x63, 0x57, 0x18, 0xd3, 0xed, 0xd0, 0x5a,
        0x4f, 0x7f,
    ];

    fn a_public_key() -> PublicKey {
        let signing = SigningKey::from_bytes(&SEED);
        let mut key_id = [0u8; 8];
        // The key id of the reference tooling is the first eight bytes of
        // the digest of the point; the test only needs it to be stable.
        key_id.copy_from_slice(&sha2::Sha256::digest(signing.verifying_key().as_bytes())[..8]);
        PublicKey {
            key_id,
            key: signing.verifying_key(),
        }
    }

    #[test]
    fn a_public_key_is_read_from_the_minisign_file() {
        let public = a_public_key();
        let mut blob = Vec::from(MINISIGN_PREFIX);
        blob.extend_from_slice(&public.key_id);
        blob.extend_from_slice(public.key.as_bytes());
        let text = format!(
            "untrusted comment: minisign public key {}\n{}\n",
            public.key_id_hex(),
            BASE64.encode(&blob)
        );
        let read = PublicKey::parse(&text).expect("the key is read");
        assert_eq!(read.key_id_hex(), public.key_id_hex());
        assert_eq!(read.hint().len(), 44);
    }

    #[test]
    fn a_malformed_public_key_is_refused() {
        assert!(PublicKey::parse("not a key").is_err());
        assert!(PublicKey::parse("").is_err());
    }

    #[test]
    fn a_secret_key_that_does_not_match_its_public_key_is_refused() {
        let public = a_public_key();
        let other = SigningKey::from_bytes(&[7u8; 32]);
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&sha2::Sha256::digest(other.verifying_key().as_bytes())[..8]);
        let other_public = PublicKey::of(key_id, other.verifying_key());
        assert_eq!(
            SecretKey::from_seed(SEED, &other_public).err(),
            Some(KeyError::Mismatch)
        );
        assert!(SecretKey::from_seed(SEED, &public).is_ok());
    }

    #[test]
    fn a_signature_holds_over_its_message_and_nowhere_else() {
        let public = a_public_key();
        let secret = SecretKey::from_seed(SEED, &public).expect("the pair");
        let signature = secret.sign(b"the message");
        assert!(public.verifies(b"the message", &signature));
        assert!(!public.verifies(b"another message", &signature));
        assert!(!public.verifies(b"the message", b"short"));
    }

    /// The material decides, and not only the key id.
    ///
    /// The key id is what the tooling prints, and the material is what the
    /// key **is**: a key written twice under two ids is the same key, and
    /// the separation of the identities of the profile must not depend on
    /// how the file happened to be written.
    #[test]
    fn the_same_material_under_two_ids_is_the_same_key() {
        let public = a_public_key();
        let other = PublicKey::of([0xAAu8; 8], public.key);
        assert_ne!(
            public.key_id_hex(),
            other.key_id_hex(),
            "the two keys carry two different ids"
        );
        assert!(
            public.is_the_same_key(&other),
            "the material is the same key, whatever the id says"
        );
        assert!(other.is_the_same_key(&public));
    }

    /// And the id decides too: two keys that carry the same id are the same
    /// key for every consumer of the profile.
    #[test]
    fn two_keys_with_the_same_id_are_the_same_key() {
        let public = a_public_key();
        let other = PublicKey::of(
            public.key_id,
            SigningKey::from_bytes(&[7u8; 32]).verifying_key(),
        );
        assert!(
            public.is_the_same_key(&other),
            "the id is what the tooling prints, and two keys with the same id are one key"
        );
    }
}
