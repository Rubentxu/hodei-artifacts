//! The profile of the deployment: what it publishes and with which identity.
//!
//! The keys are read from the **configuration** and never from the
//! repository: a key in a repository is a key in every clone of it. A
//! configured key that cannot be read stops the boot, because a surface
//! that cannot sign what it promises is worse than one that is absent.

use super::document;
use super::keys::{PublicKey, SecretKey};

/// An identity Hodei signs with.
#[derive(Clone)]
pub struct Signer {
    secret: SecretKey,
    public: PublicKey,
}

impl Signer {
    /// The key id, in uppercase hexadecimal.
    pub fn key_id_hex(&self) -> String {
        self.public.key_id_hex()
    }

    /// The public key of the signer.
    pub fn public_key(&self) -> &PublicKey {
        &self.public
    }

    /// Signs a statement into a bundle of the profile.
    pub fn sign(&self, statement: &serde_json::Value) -> Vec<u8> {
        document::sign(&self.secret, statement)
    }
}

/// What the deployment publishes, and with which identity.
#[derive(Clone, Default)]
pub struct Profile {
    /// The account the deployment publishes in.
    ///
    /// The profile signs **always** over this account: the lists it serves
    /// describe the repository of the deployment and never the repository of
    /// whoever asks. An empty account is a deployment without a profile.
    pub account: String,
    /// The project Hodei publishes as its own tool: a host name, such as
    /// `mytool.example.com`.
    pub project: String,
    /// The hosted raw repository where the bundles and the artifacts live.
    pub repository: String,
    /// The identity that signs the release list of Hodei's own project.
    pub publisher: Option<Signer>,
    /// The identity that signs the approval lists of other projects.
    pub stamper: Option<Signer>,
    /// The public keys of the vendors whose bundles Hodei verifies before
    /// it approves them.
    pub vendors: Vec<PublicKey>,
    /// How long a signed list is valid.
    pub list_ttl_secs: u64,
}

impl Profile {
    /// The profile of a deployment that does not publish packslip releases.
    pub fn disabled() -> Self {
        Self {
            list_ttl_secs: 86_400,
            ..Default::default()
        }
    }

    /// Whether the deployment publishes a profile at all.
    pub fn is_enabled(&self) -> bool {
        !self.account.is_empty()
    }

    /// The profile of the configuration.
    ///
    /// # Errors
    ///
    /// A message naming what is wrong: an account that is not named or not
    /// a name, a project that is not a host name, a repository without a
    /// name, or a key that is configured and cannot be read. A deployment
    /// that cannot sign what it promises does not boot.
    pub fn from_config(config: &crate::config::PackslipConfig) -> Result<Self, String> {
        if !config.enabled {
            return Ok(Self::disabled());
        }
        let account = config.account.trim().to_string();
        if account.is_empty() {
            return Err(
                "the packslip account is not named: the profile signs always over the account of \
                 the deployment, and a deployment that does not say in which account it publishes \
                 does not boot"
                    .to_string(),
            );
        }
        if hodei_authz::AccountId::new(account.clone()).is_err() {
            return Err(format!(
                "the packslip account {account} is not a name: it is the account the profile signs \
                 over"
            ));
        }
        let project = config.project.trim().to_string();
        if project.is_empty() {
            return Err("the packslip project is not named".to_string());
        }
        if project.contains('/') {
            return Err(format!(
                "the packslip project {project} is not a host name: the release list of a project \
                 with a path is not served by this increment"
            ));
        }
        if !is_a_host_name(&project) {
            return Err(format!("the packslip project {project} is not a host name"));
        }
        let repository = config.repository.trim().to_string();
        if repository.is_empty() {
            return Err("the packslip repository is not named".to_string());
        }
        let publisher = the_signer(
            &config.publisher_key_path,
            &config.publisher_public_key_path,
            "publisher",
        )?;
        let stamper = the_signer(
            &config.stamper_key_path,
            &config.stamper_public_key_path,
            "stamper",
        )?;
        let mut vendors = Vec::new();
        for path in &config.vendor_public_key_paths {
            vendors.push(
                PublicKey::read(path)
                    .map_err(|error| format!("the packslip vendor key {path}: {error}"))?,
            );
        }
        the_distinct_identities(publisher.as_ref(), stamper.as_ref(), &vendors)?;
        Ok(Self {
            account,
            project,
            repository,
            publisher,
            stamper,
            vendors,
            list_ttl_secs: config.list_ttl_secs,
        })
    }
}

/// The three identities of the profile are three **different** keys.
///
/// The separation is the point of the profile, and it is not an aspiration:
/// an approval that could be read as the signature of the vendor it
/// approves is exactly what an approval must never be, and a vendor whose
/// key is the key of the publisher would make Hodei's own signature stand
/// for the vendor's. The keys are compared by their key id and by their
/// material, and **never** by their path: the same key under two paths is
/// the same key, and two different paths are not two different keys.
///
/// # Errors
///
/// A message naming the two roles that share a key. A deployment whose
/// identities are not separate does not boot: it would sign an approval
/// that could be read as the vendor's.
fn the_distinct_identities(
    publisher: Option<&Signer>,
    stamper: Option<&Signer>,
    vendors: &[PublicKey],
) -> Result<(), String> {
    if let (Some(publisher), Some(stamper)) = (publisher, stamper)
        && publisher.public_key().is_the_same_key(stamper.public_key())
    {
        return Err(format!(
            "the packslip publisher and the packslip stamper are the same key ({}): an approval \
             signed with it could be read as the signature of the publisher, and that is exactly \
             what an approval must never be",
            publisher.key_id_hex()
        ));
    }
    for vendor in vendors {
        if let Some(publisher) = publisher
            && vendor.is_the_same_key(publisher.public_key())
        {
            return Err(format!(
                "the packslip vendor key {} is the key of the packslip publisher: the signature of \
                 the vendor would be the signature of Hodei",
                vendor.key_id_hex()
            ));
        }
        if let Some(stamper) = stamper
            && vendor.is_the_same_key(stamper.public_key())
        {
            return Err(format!(
                "the packslip vendor key {} is the key of the packslip stamper: an approval signed \
                 with it could be read as the signature of the vendor, and that is exactly what an \
                 approval must never be",
                vendor.key_id_hex()
            ));
        }
    }
    // Two vendors with the same key are one vendor declared twice, and the
    // list of approvals would name the same identity under two names: the
    // separation of the identities is not only between the roles of Hodei
    // and the vendors, but also between the vendors themselves.
    for (index, vendor) in vendors.iter().enumerate() {
        for other in &vendors[index + 1..] {
            if vendor.is_the_same_key(other) {
                return Err(format!(
                    "the packslip vendor key {} is declared twice: two vendors with the same key \
                     are one vendor, and the identities of the profile are distinct",
                    vendor.key_id_hex()
                ));
            }
        }
    }
    Ok(())
}

/// The signer of a role, read from the configuration.
fn the_signer(secret_path: &str, public_path: &str, role: &str) -> Result<Option<Signer>, String> {
    if secret_path.trim().is_empty() && public_path.trim().is_empty() {
        return Ok(None);
    }
    if secret_path.trim().is_empty() || public_path.trim().is_empty() {
        return Err(format!(
            "the packslip {role} key needs both the secret key and its public key"
        ));
    }
    let public = PublicKey::read(public_path)
        .map_err(|error| format!("the packslip {role} public key {public_path}: {error}"))?;
    let secret = SecretKey::read(secret_path, &public)
        .map_err(|error| format!("the packslip {role} secret key {secret_path}: {error}"))?;
    Ok(Some(Signer { secret, public }))
}

/// Whether the name is a host name: dot-separated labels of lowercase
/// letters, digits and dashes.
fn is_a_host_name(name: &str) -> bool {
    name.contains('.')
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_profile_publishes_nothing() {
        let config = crate::config::PackslipConfig::default();
        let profile = Profile::from_config(&config).expect("the profile");
        assert!(profile.publisher.is_none());
        assert!(profile.stamper.is_none());
    }

    #[test]
    fn a_project_that_is_not_a_host_name_is_refused() {
        let mut config = crate::config::PackslipConfig {
            enabled: true,
            repository: "packslip".to_string(),
            project: "example.com/tools/mytool".to_string(),
            ..Default::default()
        };
        assert!(Profile::from_config(&config).is_err());

        config.project = "MyTool".to_string();
        assert!(Profile::from_config(&config).is_err());
    }

    #[test]
    fn a_profile_without_a_repository_is_refused() {
        let config = crate::config::PackslipConfig {
            enabled: true,
            project: "mytool.example.com".to_string(),
            ..Default::default()
        };
        assert!(Profile::from_config(&config).is_err());
    }

    /// The error of a profile that must not boot.
    fn the_error_of(config: &crate::config::PackslipConfig) -> String {
        match Profile::from_config(config) {
            Ok(_) => panic!("the profile must not boot with these identities"),
            Err(error) => error,
        }
    }

    /// A configuration of the three identities, with the paths of the pairs.
    fn the_three_identities(
        directory: &std::path::Path,
    ) -> (crate::config::PackslipConfig, String) {
        let publisher = crate::packslip::keys::write_pair(directory, "publisher", [1u8; 32])
            .expect("the publisher pair is written");
        let stamper = crate::packslip::keys::write_pair(directory, "stamper", [2u8; 32])
            .expect("the stamper pair is written");
        let vendor = crate::packslip::keys::write_pair(directory, "vendor", [3u8; 32])
            .expect("the vendor pair is written");
        let config = crate::config::PackslipConfig {
            enabled: true,
            account: "acme".to_string(),
            project: "mytool.example.com".to_string(),
            repository: "packslip".to_string(),
            publisher_key_path: publisher.0.clone(),
            publisher_public_key_path: publisher.1.clone(),
            stamper_key_path: stamper.0.clone(),
            stamper_public_key_path: stamper.1.clone(),
            vendor_public_key_paths: vec![vendor.1.clone()],
            ..Default::default()
        };
        (config, publisher.0)
    }

    /// A profile that does not say in which account it publishes does not
    /// boot: the lists it serves would describe whatever repository the
    /// caller happens to have.
    #[test]
    fn a_profile_without_an_account_stops_the_boot() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (mut config, _) = the_three_identities(tmp.path());
        config.account = String::new();
        let error = the_error_of(&config);
        assert!(
            error.contains("account"),
            "the error names the account that is missing: {error}"
        );
        config.account = "not a name".to_string();
        let error = the_error_of(&config);
        assert!(
            error.contains("account"),
            "the error names the account that is not a name: {error}"
        );
    }

    #[test]
    fn the_three_identities_of_the_profile_are_three_different_keys() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (config, _) = the_three_identities(tmp.path());
        assert!(
            Profile::from_config(&config).is_ok(),
            "three different keys are a profile that can boot"
        );
    }

    #[test]
    fn a_stamper_that_is_the_publisher_stops_the_boot() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (mut config, publisher_secret) = the_three_identities(tmp.path());
        let publisher_public = config.publisher_public_key_path.clone();
        config.stamper_key_path = publisher_secret;
        config.stamper_public_key_path = publisher_public;
        let error = the_error_of(&config);
        assert!(
            error.contains("publisher") && error.contains("stamper"),
            "the error names the two roles that share a key: {error}"
        );
    }

    #[test]
    fn a_vendor_that_is_the_publisher_or_the_stamper_stops_the_boot() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (mut config, _) = the_three_identities(tmp.path());
        let publisher_public = config.publisher_public_key_path.clone();
        let stamper_public = config.stamper_public_key_path.clone();
        config.vendor_public_key_paths = vec![publisher_public];
        let error = the_error_of(&config);
        assert!(
            error.contains("vendor") && error.contains("publisher"),
            "the error names the two roles that share a key: {error}"
        );
        config.vendor_public_key_paths = vec![stamper_public];
        let error = the_error_of(&config);
        assert!(
            error.contains("vendor") && error.contains("stamper"),
            "the error names the two roles that share a key: {error}"
        );
    }

    /// Two vendors with the same key are one vendor declared twice, and the
    /// deployment does not boot: the identities of the profile are
    /// distinct, and the vendors are identities too.
    #[test]
    fn two_vendors_with_the_same_key_stop_the_boot() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (mut config, _) = the_three_identities(tmp.path());
        let vendor = config.vendor_public_key_paths[0].clone();
        config.vendor_public_key_paths = vec![vendor.clone(), vendor];
        let error = the_error_of(&config);
        assert!(
            error.contains("vendor") && error.contains("twice"),
            "the error names the two vendors that share a key: {error}"
        );
    }

    #[test]
    fn the_same_key_under_two_paths_is_the_same_key() {
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let (mut config, _publisher_secret) = the_three_identities(tmp.path());
        let publisher_public = config.publisher_public_key_path.clone();
        // The same key, written under another name: the path is not what
        // separates the identities.
        let other = crate::packslip::keys::write_pair(tmp.path(), "publisher-again", [1u8; 32])
            .expect("the pair is written");
        assert_ne!(other.1, publisher_public, "the two files have two paths");
        let one = crate::packslip::keys::PublicKey::read(&publisher_public)
            .expect("the publisher key is read");
        let two =
            crate::packslip::keys::PublicKey::read(&other.1).expect("the other public key is read");
        assert_eq!(
            one.key_id_hex(),
            two.key_id_hex(),
            "the two files carry the same key"
        );
        config.stamper_key_path = other.0;
        config.stamper_public_key_path = other.1;
        let error = the_error_of(&config);
        assert!(
            error.contains("publisher") && error.contains("stamper"),
            "the error names the two roles that share a key: {error}"
        );
    }
}
