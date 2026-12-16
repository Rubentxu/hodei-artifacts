//! The observation of a deployment, as Hodei reads it (HSP-475).
//!
//! A deployment observation says which artifact digest a Kubernetes
//! Deployment is actually running. The digest is accredited **only**
//! from the `imageID` of a running pod's container status
//! (`<registry>@sha256:<hex>`): never from `spec.image`, which is what
//! the Deployment *desired*, and never from the container status
//! `image` field, which is the digest of the image *config*, not of
//! the image. The desired image is kept verbatim beside the effective
//! digest so the distance between the two stays visible.
//!
//! # The provenance of the digest
//!
//! - `pinned-in-spec`: the desired image already carried
//!   `@sha256:<hex>` and it coincides with the running digest.
//! - `resolved-by-running-pod`: the runtime resolved the digest; the
//!   spec's tag (or a different pin) does not accredit anything.
//!
//! # Withdrawal and expiry (v1 limitation, honest)
//!
//! An observation can be withdrawn by a later observation with
//! `state: withdrawn` carrying the same claim — see the collector.
//! The `valid_to` expiry of an observation does **not** withdraw the
//! graph edge it supports: the freshness dimension declares the
//! support expired, and the edge stays until a withdrawal arrives.

use crate::domain::content::ContentDigest;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The schema identifier of a deployment observation.
pub const DEPLOYMENT_OBSERVATION_SCHEMA: &str = "hodei.deployment-observation/1";

/// The version of that schema.
pub const DEPLOYMENT_OBSERVATION_SCHEMA_VERSION: &str = "1";

/// Where the effective digest comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DigestProvenance {
    /// The desired image already pinned this digest in the spec.
    PinnedInSpec,
    /// A running pod's `imageID` resolved the digest.
    ResolvedByRunningPod,
}

impl DigestProvenance {
    /// The name of the provenance, as it is written.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PinnedInSpec => "pinned-in-spec",
            Self::ResolvedByRunningPod => "resolved-by-running-pod",
        }
    }
}

/// Whether the deployment was seen running or seen gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentObservationState {
    /// The deployment was observed running this digest.
    Observed,
    /// The deployment (or this digest of it) was observed gone: this
    /// observation withdraws the claim it carries.
    Withdrawn,
}

impl DeploymentObservationState {
    /// The name of the state, as it is written.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// Who the deployment belongs to, in the words of its labels and
/// annotations. Absent is unknown (`null`), never invented.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DeploymentOwner {
    /// `app.kubernetes.io/name`.
    #[serde(default)]
    pub app_name: Option<String>,
    /// `app.kubernetes.io/instance`.
    #[serde(default)]
    pub instance: Option<String>,
    /// `app.kubernetes.io/managed-by`.
    #[serde(default)]
    pub managed_by: Option<String>,
    /// The Helm release (`meta.helm.sh/release-name` annotation).
    #[serde(default)]
    pub helm_release: Option<String>,
    /// The Helm release namespace (`meta.helm.sh/release-namespace`).
    #[serde(default)]
    pub helm_namespace: Option<String>,
}

/// Why a deployment observation is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeploymentObservationError {
    /// The schema identifier is not the one this contract speaks.
    #[error("the deployment observation schema is not {DEPLOYMENT_OBSERVATION_SCHEMA}")]
    Schema,
    /// A field is malformed or missing. The value is never echoed.
    #[error("the field `{0}` is not well formed")]
    Field(&'static str),
    /// The effective digest is not a well-formed `sha256:<64 hex>`.
    #[error("the effective digest is not well formed")]
    Digest,
    /// The declared provenance does not hold against the desired image.
    #[error("the digest provenance does not hold for the desired image")]
    Provenance,
    /// The observation times are incoherent.
    #[error("the observation times are not coherent")]
    Times,
}

/// One observation of one container of one Deployment, by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeploymentObservation {
    /// Always [`DEPLOYMENT_OBSERVATION_SCHEMA`].
    pub schema: String,
    /// The cluster the deployment runs in, in the deployment's own name.
    pub cluster: String,
    /// The namespace of the deployment.
    pub namespace: String,
    /// Always `Deployment`.
    pub kind: String,
    /// The name of the deployment.
    pub name: String,
    /// The Kubernetes UID of the deployment.
    pub uid: String,
    /// The container this observation is about.
    pub container: String,
    /// `spec` image verbatim. It never accredits the digest.
    pub desired_image: String,
    /// The effective digest, `sha256:<64 hex>`, from the running
    /// pod's `imageID` only.
    pub effective_digest: String,
    /// The `imageID` of the running pod, verbatim.
    pub effective_image_id: String,
    /// How the effective digest was provenanced.
    pub digest_provenance: DigestProvenance,
    /// The pods that resolved it, sorted.
    pub pod_names: Vec<String>,
    /// `metadata.generation` of the deployment, when the API said it.
    pub generation: Option<u64>,
    /// `metadata.resourceVersion` of the deployment, when known.
    pub resource_version: Option<String>,
    /// The `resourceVersion` of the list that carried the deployment.
    pub list_resource_version: Option<String>,
    /// `deployment.kubernetes.io/revision`, when annotated.
    pub deployment_revision: Option<String>,
    /// When this (deployment, container, digest) was first seen.
    pub first_seen_at: DateTime<Utc>,
    /// When it was last seen.
    pub last_seen_at: DateTime<Utc>,
    /// When this observation stops being asserted. Its expiry does
    /// not withdraw the supported edge (v1 limitation, declared in
    /// the module docs).
    pub expires_at: DateTime<Utc>,
    /// Who owns the deployment, in its own labels and annotations.
    pub owner: DeploymentOwner,
    /// Whether the deployment was seen running or seen gone.
    pub state: DeploymentObservationState,
}

/// Parses a `sha256:<64 lowercase hex>` digest.
pub fn parse_sha256_digest(text: &str) -> Option<ContentDigest> {
    let hex = text.strip_prefix("sha256:")?;
    let digest = ContentDigest::sha256(hex);
    (hex.len() == 64
        && hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && digest.value == hex
        && digest.is_well_formed())
        .then_some(digest)
}

/// The digest of an `imageID` (`<registry>@sha256:<hex>`), when it
/// carries one. The registry may carry a port
/// (`127.0.0.1:32000/app@sha256:...`): the split is on the **last**
/// `@`, never on a colon.
pub fn digest_from_image_id(image_id: &str) -> Option<ContentDigest> {
    let (_, digest) = image_id.rsplit_once('@')?;
    parse_sha256_digest(digest)
}

/// The digest a desired image pins in the spec (`name[:tag]@sha256:<hex>`),
/// when it pins one. A bare tag pins nothing.
pub fn pinned_digest(desired_image: &str) -> Option<ContentDigest> {
    digest_from_image_id(desired_image)
}

/// The provenance of `effective` for `desired_image`: pinned only
/// when the spec pinned exactly this digest.
pub fn provenance_for(desired_image: &str, effective: &ContentDigest) -> DigestProvenance {
    match pinned_digest(desired_image) {
        Some(pinned) if pinned == *effective => DigestProvenance::PinnedInSpec,
        _ => DigestProvenance::ResolvedByRunningPod,
    }
}

impl DeploymentObservation {
    /// The canonical bytes of the observation (the evidence content):
    /// the serialization of this struct, whose field order is the
    /// canonical order.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("an observation always serializes")
    }

    /// The effective digest, parsed, when it is well formed.
    pub fn effective_digest_parsed(&self) -> Option<ContentDigest> {
        parse_sha256_digest(&self.effective_digest)
    }

    /// The uniform external identity of this observation: the
    /// deployment and container it is about, and the first twelve
    /// hex characters of the digest it asserts. A digest change is a
    /// new external identity; a withdrawal reuses the old one.
    pub fn source_external_id(&self) -> String {
        let hex = self
            .effective_digest
            .strip_prefix("sha256:")
            .unwrap_or(&self.effective_digest);
        let short: &str = hex.get(..12).unwrap_or(hex);
        format!(
            "k8s:{}/{}/Deployment/{}#{}@{}",
            self.cluster, self.namespace, self.name, self.container, short
        )
    }

    /// Checks the observation against its contract, failing closed.
    pub fn validate(&self) -> Result<(), DeploymentObservationError> {
        if self.schema != DEPLOYMENT_OBSERVATION_SCHEMA {
            return Err(DeploymentObservationError::Schema);
        }
        if self.kind != "Deployment" {
            return Err(DeploymentObservationError::Field("kind"));
        }
        for (value, field) in [
            (&self.cluster, "cluster"),
            (&self.namespace, "namespace"),
            (&self.name, "name"),
            (&self.uid, "uid"),
            (&self.container, "container"),
            (&self.desired_image, "desired_image"),
            (&self.effective_image_id, "effective_image_id"),
        ] {
            if value.trim().is_empty() {
                return Err(DeploymentObservationError::Field(field));
            }
        }
        let effective = self
            .effective_digest_parsed()
            .ok_or(DeploymentObservationError::Digest)?;
        // The accredited digest is the one the running pod's imageID
        // carries. An observation whose declared digest disagrees
        // with its own imageID accredits nothing.
        if digest_from_image_id(&self.effective_image_id) != Some(effective.clone()) {
            return Err(DeploymentObservationError::Digest);
        }
        if provenance_for(&self.desired_image, &effective) != self.digest_provenance {
            return Err(DeploymentObservationError::Provenance);
        }
        let sorted = self.pod_names.windows(2).all(|pair| pair[0] < pair[1]);
        if !sorted {
            return Err(DeploymentObservationError::Field("pod_names"));
        }
        if self.state == DeploymentObservationState::Observed && self.pod_names.is_empty() {
            return Err(DeploymentObservationError::Field("pod_names"));
        }
        if self.expires_at <= self.first_seen_at || self.last_seen_at < self.first_seen_at {
            return Err(DeploymentObservationError::Times);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn moment(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_767_322_800 + secs, 0).single().expect("a moment")
    }

    fn hex64(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn observation() -> DeploymentObservation {
        let digest = format!("sha256:{}", hex64('a'));
        DeploymentObservation {
            schema: DEPLOYMENT_OBSERVATION_SCHEMA.to_string(),
            cluster: "hodei-lab".to_string(),
            namespace: "fabric-dev".to_string(),
            kind: "Deployment".to_string(),
            name: "controller".to_string(),
            uid: "uid-1".to_string(),
            container: "controller".to_string(),
            desired_image: "127.0.0.1:32000/fabric-dev/controller@sha256:".to_string()
                + &hex64('a'),
            effective_digest: digest,
            effective_image_id: "127.0.0.1:32000/fabric-dev/controller@sha256:".to_string()
                + &hex64('a'),
            digest_provenance: DigestProvenance::PinnedInSpec,
            pod_names: vec!["controller-abc".to_string()],
            generation: Some(3),
            resource_version: Some("991".to_string()),
            list_resource_version: Some("990".to_string()),
            deployment_revision: Some("7".to_string()),
            first_seen_at: moment(0),
            last_seen_at: moment(10),
            expires_at: moment(600),
            owner: DeploymentOwner {
                app_name: Some("controller".to_string()),
                ..DeploymentOwner::default()
            },
            state: DeploymentObservationState::Observed,
        }
    }

    #[test]
    fn an_image_id_with_a_registry_port_yields_its_digest() {
        let hex = hex64('e');
        let image_id = format!("127.0.0.1:32000/fabric-dev/controller@sha256:{hex}");
        assert_eq!(
            digest_from_image_id(&image_id),
            Some(ContentDigest::sha256(&hex))
        );
        // A registry with a port and no digest pins nothing.
        assert_eq!(digest_from_image_id("localhost:5000/app:v1"), None);
        assert_eq!(digest_from_image_id("docker.io/library/app"), None);
        // Uppercase hex is not the canonical form and does not parse.
        let upper = format!("reg/app@sha256:{}", "A".repeat(64));
        assert_eq!(digest_from_image_id(&upper), None);
    }

    #[test]
    fn a_pinned_spec_coinciding_with_the_running_digest_is_pinned_in_spec() {
        let effective = ContentDigest::sha256(hex64('a'));
        let desired = format!("reg.example.com/app@sha256:{}", hex64('a'));
        assert_eq!(
            provenance_for(&desired, &effective),
            DigestProvenance::PinnedInSpec
        );
        // A tag pins nothing: the running pod resolved the digest.
        assert_eq!(
            provenance_for("reg.example.com/app:v1.2.3", &effective),
            DigestProvenance::ResolvedByRunningPod
        );
        // A different pin does not accredit the running digest either.
        let other = format!("reg.example.com/app@sha256:{}", hex64('b'));
        assert_eq!(
            provenance_for(&other, &effective),
            DigestProvenance::ResolvedByRunningPod
        );
    }

    #[test]
    fn a_well_formed_pinned_observation_validates() {
        assert_eq!(observation().validate(), Ok(()));
    }

    #[test]
    fn an_observation_whose_digest_disagrees_with_its_image_id_is_refused() {
        let mut observation = observation();
        observation.effective_digest = format!("sha256:{}", hex64('b'));
        observation.desired_image =
            format!("127.0.0.1:32000/fabric-dev/controller@sha256:{}", hex64('b'));
        observation.digest_provenance = DigestProvenance::PinnedInSpec;
        // effective_image_id still carries the 'a' digest: the declared
        // digest is not the running pod's, so nothing is accredited.
        assert_eq!(
            observation.validate(),
            Err(DeploymentObservationError::Digest)
        );
    }

    #[test]
    fn a_false_pinned_provenance_is_refused() {
        let mut observation = observation();
        observation.desired_image = "127.0.0.1:32000/fabric-dev/controller:v9".to_string();
        assert_eq!(
            observation.validate(),
            Err(DeploymentObservationError::Provenance)
        );
    }

    #[test]
    fn unsorted_pods_and_incoherent_times_are_refused() {
        let mut unsorted = observation();
        unsorted.pod_names = vec!["b-pod".to_string(), "a-pod".to_string()];
        assert_eq!(
            unsorted.validate(),
            Err(DeploymentObservationError::Field("pod_names"))
        );

        let mut second = observation();
        second.expires_at = second.first_seen_at;
        assert_eq!(
            second.validate(),
            Err(DeploymentObservationError::Times)
        );
    }

    #[test]
    fn the_external_identity_carries_the_first_twelve_hex_characters() {
        assert_eq!(
            observation().source_external_id(),
            format!("k8s:hodei-lab/fabric-dev/Deployment/controller#controller@{}", "a".repeat(12))
        );
    }
}
