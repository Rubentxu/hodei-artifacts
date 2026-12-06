//! HSP-402 — the S3 capabilities: what the backend really honors, and
//! what the store may claim of it.
//!
//! **THIS COMMIT IS NOT THE DELIVERABLE.** The tests that fail here are
//! the RED the verification requires: on this tree (`95faab9`) the store
//! sends every precondition it knows, the `head_bucket` preflight is
//! the whole capability claim there is, and a backend that accepts a
//! condition and ignores it degrades silently -- the exact degradation
//! the ACs refuse. The declared matrix of capabilities (documented /
//! observed / unsupported / unknown, per operation and version) that
//! turns these assertions green lands in the following commits.
//!
//! The oracle is the task's: a **double that ignores the condition**,
//! and a double that answers **409/412**. The control backend that
//! honors its conditions already passes every assertion: the fixture
//! discriminates.

mod common;

use aws_sdk_s3::primitives::ByteStream;
use common::conditional_double::{ConditionalDouble, Conditions};
use hodei_hub::blob::BlobStore;
use hodei_hub::reclaim::ConditionalOutcome;
use hodei_hub_s3::{S3BlobConfig, S3BlobStore};

/// A store over a freshly created bucket of the double.
async fn a_store(double: &std::sync::Arc<ConditionalDouble>, bucket: &str) -> S3BlobStore {
    let client = double.client().await;
    client
        .create_bucket()
        .bucket(bucket)
        .send()
        .await
        .expect("el cubo del doble se crea");
    S3BlobStore::new(client, S3BlobConfig::new(bucket)).expect("el almacen abre")
}

/// THE CLAIM, anchored to the code: the only capability statement the
/// boot makes about an S3 backend is the `head_bucket` preflight
/// (`src/bootstrap.rs`) and the readiness check (`src/readiness.rs`).
/// It says "the credentials reach the bucket" and nothing else: a
/// backend that ignores every precondition answers it with a green
/// light, and the store cannot even name that difference -- the
/// collector's question is answered `true` by the type, without asking
/// the backend or the declaration.
#[tokio::test]
async fn the_head_bucket_probe_greenlights_a_backend_that_ignores_conditions() {
    let double = ConditionalDouble::ignoring_conditions();
    let client = double.client().await;
    client
        .create_bucket()
        .bucket("hsp402-probe")
        .send()
        .await
        .expect("el cubo del doble se crea");
    // The preflight the deployment runs (the call of
    // `the_content_store`): it passes. This is ALL the evidence the
    // boot has about the backend's guarantees.
    client
        .head_bucket()
        .bucket("hsp402-probe")
        .send()
        .await
        .expect("the access probe passes: head_bucket only proves access");
    let store =
        S3BlobStore::new(client, S3BlobConfig::new("hsp402-probe")).expect("el almacen abre");
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    assert!(
        !conditional.supports_conditional_delete(),
        "head_bucket only proves access: a backend never accredited for \
         conditional delete (the probe cannot measure it and the store \
         declares nothing) must not be answered `true` -- the capability \
         must come from a declared matrix, fail closed, and name itself"
    );
}

/// AC2 (the negative case): a server that **ignores `If-Match`** on
/// DELETE silently destroys the unmarked version, and the store reports
/// the deletion as `Applied` -- the collector is told the marked
/// version was released when what died was the version nobody marked.
/// The same scenario against a backend that honors the condition is
/// `NotApplied` and the unmarked version survives.
#[tokio::test]
async fn a_delete_that_ignores_if_match_silently_destroys_an_unmarked_version() {
    let double = ConditionalDouble::ignoring_conditions();
    let client_of = double.client().await;
    let store = a_store(&double, "hsp402-del").await;
    let bytes = b"the good content of the blob".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    store.put(&bytes).await.expect("la publicacion entra");
    let key = store.the_key_of(&digest);
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    let marker = conditional
        .head_marker(&digest)
        .await
        .expect("la marca se lee")
        .expect("el blob esta");
    // A rewrite lands while the pass holds the mark: the current version
    // is no longer the marked one.
    client_of
        .put_object()
        .bucket("hsp402-del")
        .key(&key)
        .body(ByteStream::from_static(
            b"a different object planted in the key",
        ))
        .send()
        .await
        .expect("la version sin marcar se planta");
    let outcome = conditional
        .delete_if_untouched(&digest, &marker)
        .await
        .expect("el veredicto del borrado condicional");
    assert!(
        matches!(outcome, ConditionalOutcome::NotApplied),
        "a backend that ignores If-Match must not be told `Applied`: the \
         store cannot prove the marked version is the one that died -- \
         the capability must be declared first, and the unaccredited \
         delete must limit itself and name `conditional delete`: {outcome:?}"
    );
    assert!(
        double.object_exists("hsp402-del", &key),
        "the unmarked version must survive a delete the store cannot prove \
         was the marked one"
    );
}

/// The control of the deleting fixture: a backend that honors
/// `If-Match` is already refused honestly today -- 412, `NotApplied`,
/// the unmarked version intact. The fixture discriminates.
#[tokio::test]
async fn a_delete_honoring_if_match_is_refused_as_not_applied() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let client_of = double.client().await;
    let store = a_store(&double, "hsp402-del-honor").await;
    let bytes = b"the good content of the blob".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    store.put(&bytes).await.expect("la publicacion entra");
    let key = store.the_key_of(&digest);
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    let marker = conditional
        .head_marker(&digest)
        .await
        .expect("la marca se lee")
        .expect("el blob esta");
    client_of
        .put_object()
        .bucket("hsp402-del-honor")
        .key(&key)
        .body(ByteStream::from_static(
            b"a different object planted in the key",
        ))
        .send()
        .await
        .expect("la version sin marcar se planta");
    let outcome = conditional
        .delete_if_untouched(&digest, &marker)
        .await
        .expect("el veredicto del borrado condicional");
    assert_eq!(outcome, ConditionalOutcome::NotApplied);
    assert!(
        double.object_exists("hsp402-del-honor", &key),
        "the unmarked version survives the honored 412"
    );
}

/// AC2 (the quarantine variant): a backend that ignores
/// `x-amz-copy-source-if-match` moves the **unmarked** version into the
/// quarantine, and the unconditional second step then releases the key.
/// The store reports `Applied`: the collector believes the marked bytes
/// are preserved under the quarantine name when what is preserved is
/// whatever version was current -- and the marked one may be gone.
#[tokio::test]
async fn a_quarantine_that_ignores_the_source_condition_moves_the_wrong_version() {
    let double = ConditionalDouble::ignoring_conditions();
    let client_of = double.client().await;
    let store = a_store(&double, "hsp402-quar").await;
    let bytes = b"the marked content".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    store.put(&bytes).await.expect("la publicacion entra");
    let key = store.the_key_of(&digest);
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    let marker = conditional
        .head_marker(&digest)
        .await
        .expect("la marca se lee")
        .expect("el blob esta");
    client_of
        .put_object()
        .bucket("hsp402-quar")
        .key(&key)
        .body(ByteStream::from_static(b"the unmarked rewrite"))
        .send()
        .await
        .expect("la version sin marcar se planta");
    let outcome = conditional
        .quarantine_if_untouched(&digest, &marker, "quarantine/run/key")
        .await
        .expect("el veredicto de la cuarentena");
    assert!(
        matches!(outcome, ConditionalOutcome::NotApplied),
        "a quarantine on a backend never accredited for the source \
         condition must not claim `Applied`: it cannot prove the moved \
         bytes are the marked version -- the capability `copy-source-if-match` \
         must be declared first and the unaccredited path must limit \
         itself: {outcome:?}"
    );
    assert!(
        double.object_exists("hsp402-quar", &key),
        "the original key must not be released on a backend the store \
         cannot condition"
    );
}

/// The control of the quarantine fixture: the honored source condition
/// is refused today (412, `NotApplied`, the original key intact).
#[tokio::test]
async fn a_quarantine_honoring_the_source_condition_is_refused_as_not_applied() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let client_of = double.client().await;
    let store = a_store(&double, "hsp402-quar-honor").await;
    let bytes = b"the marked content".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    store.put(&bytes).await.expect("la publicacion entra");
    let key = store.the_key_of(&digest);
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    let marker = conditional
        .head_marker(&digest)
        .await
        .expect("la marca se lee")
        .expect("el blob esta");
    client_of
        .put_object()
        .bucket("hsp402-quar-honor")
        .key(&key)
        .body(ByteStream::from_static(b"the unmarked rewrite"))
        .send()
        .await
        .expect("la version sin marcar se planta");
    let outcome = conditional
        .quarantine_if_untouched(&digest, &marker, "quarantine/run/key")
        .await
        .expect("el veredicto de la cuarentena");
    assert_eq!(outcome, ConditionalOutcome::NotApplied);
    assert!(
        double.object_exists("hsp402-quar-honor", &key),
        "the original key survives the honored 412"
    );
}

/// AC2 (the 409 half): AWS documents that a concurrent conditional
/// writer can be answered **409 Conflict** instead of 412. The store's
/// precondition detection knows only `PreconditionFailed`: the refusal
/// that means "someone else holds the key" is reported as an
/// unavailable store, and the publication dies instead of converging
/// through the honest settle criterion. 409 and 412 are the same
/// family; neither is an outage.
#[tokio::test]
async fn a_backend_that_refuses_a_duplicate_with_409_conflict_is_not_an_unavailable_store() {
    let double = ConditionalDouble::with_conditions(Conditions::Conflict409);
    let store = a_store(&double, "hsp402-conflict").await;
    let bytes = b"the content that converges".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    store
        .put(&bytes)
        .await
        .expect("la primera publicacion entra");
    let second = store.put(&bytes).await;
    assert!(
        second.is_ok(),
        "409 Conflict is the precondition family, not an outage: the \
         publication converges through the settle criterion -- the store \
         distinguishes 409/412, timeout and a lost ack instead of \
         failing the caller: {:?}",
        second.err()
    );
    store
        .verify(&digest)
        .await
        .expect("el contenido converge integro");
}
