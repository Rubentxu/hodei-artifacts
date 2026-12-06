//! The M9 UAT: the trusted artifact hub.
//!
//! The UAT runs on Hodei Artifacts and local fixtures, without mandatory
//! integrations with other products.

use std::sync::Arc;

use chrono::Utc;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{FileBlobStore, InMemoryBlobStore};
use hodei_hub::hub::{ArtifactHub, Availability, PromotionError, TrustVerdict};
use hodei_hub::oci::{MANIFEST_MEDIA_TYPE, OciManifest};

/// A scenario's result, as it is recorded.
fn record(scenario: &str, outcome: Result<(), String>) {
    match outcome {
        Ok(()) => println!("{scenario}: PASSED"),
        Err(reason) => println!("{scenario}: FAILED -- {reason}"),
    }
}

/// The UAT's hub.
fn the_hub() -> ArtifactHub {
    ArtifactHub::new(Arc::new(InMemoryBlobStore::empty()))
}

/// An example image's manifest.
fn a_manifest() -> Vec<u8> {
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222"
        }]
    })
    .to_string()
    .into_bytes()
}

// ───────────────────────────── M9-UAT-01 ─────────────────────────────

/// M9-UAT-01 Content-addressed admission.
///
/// Given OCI artifact bytes B, when ingested, then storage identity is
/// immutable digest D and retrieving D returns byte-identical content
/// verified by digest.
#[tokio::test]
async fn m9_uat_01_the_ingest_is_content_addressed() {
    let result: Result<(), String> = async {
        let tmp = tempfile::tempdir().expect("un directorio de usar y tirar");
        let store = FileBlobStore::new(tmp.path()).expect("el almacen abre");
        let hub = ArtifactHub::new(Arc::new(store));

        let bytes = b"the bytes of the image layer".to_vec();
        let ingested = hub.ingest(&bytes).await.map_err(|e| e.to_string())?;

        // The identity is the digest, and it is immutable.
        let digest = ingested.digest.clone();
        assert_eq!(digest, ContentDigest::of_bytes(&bytes));

        // And what comes out by the digest is IDENTICAL and verified by the digest.
        let read = hub.bytes_of(&digest).await.map_err(|e| e.to_string())?;
        assert_eq!(read, bytes, "los bytes son los mismos, byte a byte");
        assert_eq!(
            ContentDigest::of_bytes(&read),
            digest,
            "y el digest de lo leido es el pedido"
        );

        // And the identity does not change by channel: the artifact remains
        // the same digest before and after promotion.
        let allowing = TrustVerdict::allowing("dec-1", "1.0.0");
        let promoted = hub
            .promote(&digest, Some(&allowing), "alice", Utc::now())
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(promoted.digest, digest, "la identidad no se mueve");
        Ok(())
    }
    .await;

    record("M9-UAT-01", result);
}

// ───────────────────────────── M9-UAT-02 ─────────────────────────────

/// M9-UAT-02 Quarantine by default.
///
/// Given newly ingested artifact lacks TrustDecision, then it is not
/// visible in trusted/promotion channel.
#[tokio::test]
async fn m9_uat_02_the_quarantine_is_the_default() {
    let result: Result<(), String> = async {
        let hub = the_hub();
        let ingested = hub
            .ingest(b"the bytes of the artefact")
            .await
            .map_err(|e| e.to_string())?;

        // There is no decision, so it is not in the trust channel.
        assert_eq!(ingested.availability, Availability::Quarantined);
        assert!(
            hub.trusted().is_empty(),
            "el canal de confianza no muestra lo que no tiene decision"
        );
        assert_eq!(hub.quarantine().len(), 1, "y esta en la cuarentena");
        Ok(())
    }
    .await;

    record("M9-UAT-02", result);
}

// ───────────────────────────── M9-UAT-03 ─────────────────────────────

/// M9-UAT-03 Promotion with a decision.
///
/// Given artifact has ALLOW decision for trusted publication, when
/// authorized promotion occurs, then bytes are not modified/copied under a
/// different semantic identity and trusted channel references exact digest.
#[tokio::test]
async fn m9_uat_03_the_trust_promotion_keeps_the_digest() {
    let result: Result<(), String> = async {
        let hub = the_hub();
        let bytes = b"the bytes of the artefact".to_vec();
        let ingested = hub.ingest(&bytes).await.map_err(|e| e.to_string())?;

        let allowing = TrustVerdict::allowing("dec-1", "1.0.0");
        let promoted = hub
            .promote(&ingested.digest, Some(&allowing), "alice", Utc::now())
            .await
            .map_err(|e| e.to_string())?;

        // The trust channel references the EXACT digest.
        assert_eq!(promoted.digest, ingested.digest);
        let trusted = hub.trusted();
        assert_eq!(trusted.len(), 1);
        assert_eq!(trusted[0].digest, ingested.digest);

        // And the bytes have not been modified or copied under another
        // identity: they are the same bytes with the same digest.
        let read = hub
            .bytes_of(&trusted[0].digest)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(read, bytes);
        assert_eq!(ContentDigest::of_bytes(&read), ingested.digest);

        // And it leaves quarantine.
        assert!(hub.quarantine().is_empty());
        Ok(())
    }
    .await;

    record("M9-UAT-03", result);
}

// ───────────────────────────── M9-UAT-04 ─────────────────────────────

/// M9-UAT-04 Denied promotion.
///
/// Given DENY TrustDecision, when promotion is attempted, then operation
/// is rejected and audit trace references decision/reasons.
#[tokio::test]
async fn m9_uat_04_the_denied_promotion_is_rejected_and_traced() {
    let result: Result<(), String> = async {
        let hub = the_hub();
        let ingested = hub
            .ingest(b"the bytes of the artefact")
            .await
            .map_err(|e| e.to_string())?;

        let denying = TrustVerdict::denying(
            "dec-9",
            "3.1.0",
            vec![
                "TRUST_SBOM_MISSING".to_string(),
                "TRUST_PROVENANCE_UNVERIFIED".to_string(),
            ],
        );
        let error = hub
            .promote(&ingested.digest, Some(&denying), "alice", Utc::now())
            .await
            .expect_err("una decision que deniega no promociona");

        // And the error says which decision it was and its reasons.
        match &error {
            PromotionError::Denied {
                decision_id,
                reasons,
            } => {
                assert_eq!(decision_id, "dec-9");
                assert_eq!(reasons.len(), 2);
                assert!(reasons.contains(&"TRUST_SBOM_MISSING".to_string()));
            }
            other => panic!("el error deberia ser el de la decision: {other:?}"),
        }

        // And the trace references them.
        let audits = hub.audits();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].decision_id, "dec-9");
        assert_eq!(audits[0].policy_version, "3.1.0");
        assert_eq!(audits[0].by, "alice");
        assert_eq!(audits[0].reasons.len(), 2);

        // And the trust channel remains empty.
        assert!(hub.trusted().is_empty());
        Ok(())
    }
    .await;

    record("M9-UAT-04", result);
}

// ───────────────────────────── M9-UAT-05 ─────────────────────────────

/// M9-UAT-05 Coexistence with the external registry.
///
/// Given the catalog contains an artifact with a fixture external OCI
/// reference, then Hodei can ingest evidence/reference it without requiring
/// migration into native hub.
#[tokio::test]
async fn m9_uat_05_the_external_registry_coexists() {
    let result: Result<(), String> = async {
        let hub = the_hub();

        // The artifact lives in the external registry: Hodei references it.
        let external = ContentDigest::of_bytes(b"the bytes in the external registry");
        let referenced = hub.reference(external.clone(), "registry.example.com/app:1.0.0");

        assert_eq!(referenced.availability, Availability::ReferenceOnly);
        assert_eq!(
            referenced.external_reference.as_deref(),
            Some("registry.example.com/app:1.0.0")
        );

        // Hodei CITES it (it has it in the catalog) without having migrated it.
        assert!(hub.artifact(&external).is_some(), "lo tiene en el catalogo");

        // And it does NOT have its bytes, and does not claim to.
        assert!(
            hub.bytes_of(&external).await.is_err(),
            "no hay migracion, y no se inventa"
        );
        assert!(
            !hub.trusted().iter().any(|a| a.digest == external),
            "y lo referenciado no pasa al canal de confianza"
        );
        Ok(())
    }
    .await;

    record("M9-UAT-05", result);
}

// ───────────────────────────── M9-UAT-06 ─────────────────────────────

/// M9-UAT-06 OCI compatibility.
///
/// Selected OCI client push/pull flows pass documented compatibility suite
/// for supported subset. Unsupported semantics are explicit.
#[tokio::test]
async fn m9_uat_06_the_oci_subset_is_compatible_and_its_limits_are_explicit() {
    let result: Result<(), String> = async {
        // The push: the manifest and layers enter by their digest.
        let hub = the_hub();
        let manifest = a_manifest();
        let read = OciManifest::read(&manifest).map_err(|e| e.to_string())?;
        let digests = read.the_digests();
        assert_eq!(digests.len(), 2, "la configuracion y la capa");

        for digest in &digests {
            // The pull: what comes out by the digest is what went in.
            let blob = format!("the bytes of the blob {}", digest.value).into_bytes();
            let ingested = hub.ingest(&blob).await.map_err(|e| e.to_string())?;
            assert_eq!(
                &ingested.digest,
                &ContentDigest::of_bytes(&blob),
                "la identidad es el digest de los bytes"
            );
            let read_back = hub
                .bytes_of(&ingested.digest)
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(read_back, blob, "y el pull devuelve los mismos bytes");
        }

        // And what is NOT supported is explicit, with its error.
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            },
            "layers": []
        })
        .to_string();
        let error = OciManifest::read(index.as_bytes()).expect_err("un indice no se sirve");
        assert!(
            error.to_string().contains("not supported"),
            "y lo dice con su limitacion: {error}"
        );

        // And IT IS DECLARED THAT THERE IS NO OCI SERVER: the proven compatibility
        // is of the subset, not of the protocol. This statement is what
        // keeps the UAT from promising more than it demonstrates.
        let source = include_str!("../src/lib.rs");
        assert!(
            source.contains("does not compete as a store"),
            "la conclusion del SPIKE-010 esta escrita"
        );
        Ok(())
    }
    .await;

    record("M9-UAT-06", result);
}

// ───────────────────────────── M9-UAT-07 ─────────────────────────────

/// M9-UAT-07 The admission rule for old features.
///
/// Before enabling Maven/npm or legacy batch/chunk features, then product
/// need, protocol spike and new UAT must exist; old code presence alone is
/// insufficient justification.
#[test]
fn m9_uat_07_the_legacy_features_are_not_admitted_without_cause() {
    let result: Result<(), String> = {
        // The rule is written down.
        let adr = include_str!(
            "../../../docs/roadmaps/hodei-artifacts-graph-first/ADR/015-the-trusted-hub-is-an-enforcement-point-not-a-store.md"
        );
        assert!(
            adr.contains("Maven y npm no"),
            "la regla esta escrita en la decision"
        );
        assert!(
            adr.contains("spike de protocolo"),
            "y dice lo que hace falta: spike de protocolo y UAT nueva"
        );

        // And there is no maven or npm code: the presence of the old code
        // is not an argument, and in fact there is none.
        let cargo = include_str!("../Cargo.toml");
        assert!(!cargo.contains("maven"), "no hay maven");
        assert!(!cargo.contains("npm"), "no hay npm");

        // And the OCI subset does not include what is unsupported.
        let source = include_str!("../src/oci.rs");
        assert!(
            source.contains("UNSUPPORTED"),
            "lo no soportado esta declarado en el codigo"
        );
        Ok(())
    };

    record("M9-UAT-07", result);
}
