//! HSP-402 — the S3 capabilities: what the backend really honors, and
//! what the store may claim of it.
//!
//! The RED that started this file (commit `51ea1d1`) proved the
//! degradation: on `95faab9` the store sent every precondition it knew,
//! the `head_bucket` preflight was the whole capability claim there is,
//! and a backend that accepted a condition and ignored it deleted the
//! unmarked version while the collector was told `Applied`.
//!
//! What measures this file now:
//!
//! - **The declared verdict gates the store.** A store whose profile
//!   does not accredit an operation sends nothing of it and believes
//!   nothing of it: the collector's question is answered from the
//!   declared matrix (`unknown` is not a pass), the conservative paths
//!   converge (plain writes repaired by the settle criterion, whole
//!   reads sliced in process, resume refused by name).
//! - **The double that ignores conditions** is still the oracle: against
//!   an accredited profile the conditions travel (the counter sees
//!   them), and against an honored backend the refusals are `NotApplied`
//!   -- the fixture discriminates.
//! - **409 and 412 are one family.** A duplicate create refused with
//!   `409 Conflict` (the code AWS documents for concurrent conditional
//!   writers) converges through the settle criterion instead of dying
//!   as an unavailable store. A timeout is NOT in the family: it is an
//!   ambiguous outcome and is never retried blindly.
//! - **The declaration is one voice with the measurement.** Every state
//!   the LocalStack profile declares `observed` is measured here against
//!   the pinned bench; where measurement and declaration disagree, this
//!   file fails. The selection is written to
//!   `target/uat/hsp402-s3-capabilities.md`, stamped with the commit.
//!
//! The rest of the declared profiles (AWS documented, Garage/RustFS/
//! SeaweedFS/Ceph) are audited by the pure declaration of
//! `hodei_hub_s3::capabilities` and by the product doc; the probes of
//! this file measure the bench this workspace actually runs.

mod common;

use aws_sdk_s3::Client;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::primitives::ByteStream;
use common::conditional_double::{ConditionalDouble, Conditions};
use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub::reclaim::ConditionalOutcome;
use hodei_hub_s3::{
    DECLARATION_DATE, S3BackendProfile, S3BlobConfig, S3BlobStore, S3Capabilities, S3Operation,
};

/// The error code of an SDK error, for the probes.
fn the_code(error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>) -> Option<String> {
    ProvideErrorMetadata::code(error).map(str::to_string)
}

/// A store over a freshly created bucket of the double, with the
/// profile the test declares. The default (`S3BlobConfig::new`) is the
/// conservative one: nothing accredited, nothing sent.
async fn a_store_with_profile(
    double: &std::sync::Arc<ConditionalDouble>,
    bucket: &str,
    profile: S3BackendProfile,
) -> S3BlobStore {
    let client = double.client().await;
    client
        .create_bucket()
        .bucket(bucket)
        .send()
        .await
        .expect("el cubo del doble se crea");
    S3BlobStore::new(client, S3BlobConfig::new(bucket).with_profile(profile))
        .expect("el almacen abre")
}

/// A store with the conservative default over a fresh bucket.
async fn a_store(bucket: &str) -> (std::sync::Arc<ConditionalDouble>, S3BlobStore) {
    let double = ConditionalDouble::ignoring_conditions();
    let store = a_store_with_profile(&double, bucket, S3BackendProfile::Unknown).await;
    (double, store)
}

/// THE CLAIM, anchored to the code: the only capability statement the
/// boot makes about an S3 backend is the `head_bucket` preflight
/// (`src/bootstrap.rs`) and the readiness check (`src/readiness.rs`).
/// It says "the credentials reach the bucket" and nothing else: a
/// backend that ignores every precondition answers it with a green
/// light -- and the store's verdict now comes from the declaration,
/// not from the probe. The conservative default accredits nothing.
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
        "head_bucket only proves access: the verdict must come from the \
         declared matrix, and the conservative default declares nothing"
    );
    let limits = store.capabilities().the_limits();
    assert_eq!(
        limits.len(),
        S3Operation::VersionMarker as usize + 1,
        "the conservative profile limits itself on every operation: {limits:?}"
    );
}

/// AC2 (the negative case, conservative path): a server that ignores
/// `If-Match` on DELETE cannot hurt a store whose declaration does not
/// accredit the condition. The unaccredited delete limits itself:
/// `NotApplied`, nothing sent, the unmarked version -- and the marked
/// one -- intact. The collector reconciles or the profile is declared;
/// no deletion pretends to be `Applied`.
#[tokio::test]
async fn an_unaccredited_delete_limits_itself_and_touches_nothing() {
    let (double, store) = a_store("hsp402-del").await;
    let bytes = b"the good content of the blob".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    let key = store.the_key_of(&digest);
    // The whole flow of this test never sends a precondition: the
    // declaration of the conservative profile accredits none.
    store.put(&bytes).await.expect("la publicacion entra");
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    // The unaccredited marker is refused by name before any condition
    // could exist.
    let marker = conditional.head_marker(&digest).await;
    assert!(
        marker.is_err(),
        "the unaccredited version marker must be refused, not guessed: {:?}",
        marker
    );
    // The honest verdict without a marker: the marked version is
    // unknown, so the delete is `NotApplied` and touches nothing.
    let marker = hodei_hub::reclaim::VersionMarker {
        key: key.clone(),
        marker: "\"whatever-the-journal-said\"".to_string(),
        length: bytes.len() as u64,
    };
    let outcome = conditional
        .delete_if_untouched(&digest, &marker)
        .await
        .expect("el veredicto del borrado condicional");
    assert_eq!(
        outcome,
        ConditionalOutcome::NotApplied,
        "an unaccredited delete must limit itself, never claim Applied"
    );
    assert!(
        double.object_exists("hsp402-del", &key),
        "the key survives a delete the store cannot prove was the marked one"
    );
    assert_eq!(
        double.conditional_requests_seen(),
        0,
        "the conservative profile sends no precondition at all"
    );
}

/// The quarantine variant, conservative path: the original key is NOT
/// released (the verdict is `NotApplied`), and the current bytes are
/// preserved under the quarantine name as best effort -- reconciliation
/// finds something, and nothing unmarked was destroyed.
#[tokio::test]
async fn an_unaccredited_quarantine_preserves_bytes_and_releases_nothing() {
    let (double, store) = a_store("hsp402-quar").await;
    let bytes = b"the marked content".to_vec();
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    let key = store.the_key_of(&digest);
    store.put(&bytes).await.expect("la publicacion entra");
    let conditional = store
        .conditional()
        .expect("la tienda contesta la pregunta del recolector");
    let marker = hodei_hub::reclaim::VersionMarker {
        key: key.clone(),
        marker: "\"whatever-the-journal-said\"".to_string(),
        length: bytes.len() as u64,
    };
    let outcome = conditional
        .quarantine_if_untouched(&digest, &marker, "quarantine/run/key")
        .await
        .expect("el veredicto de la cuarentena");
    assert_eq!(
        outcome,
        ConditionalOutcome::NotApplied,
        "an unaccredited quarantine must not claim Applied"
    );
    assert!(
        double.object_exists("hsp402-quar", &key),
        "the original key is not released on a backend the store cannot condition"
    );
    assert!(
        double.object_exists("hsp402-quar", "quarantine/run/key"),
        "the current bytes are preserved under the quarantine name for reconciliation"
    );
    assert_eq!(
        double.conditional_requests_seen(),
        0,
        "the conservative quarantine sends no condition either"
    );
}

/// The control of the deleting fixture, ACCREDITED path: a profile
/// that documents `If-Match` (aws) sends it (the counter sees it), and
/// a backend that honors the condition refuses with 412 -- `NotApplied`,
/// the unmarked version intact. The fixture discriminates: the same
/// scenario against the ignoring double is the RED the commit
/// `51ea1d1` proved, and the bench LocalStack itself measures as a
/// backend that ignores this very condition.
#[tokio::test]
async fn an_accredited_delete_sends_the_condition_and_an_honored_backend_refuses_it() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let client_of = double.client().await;
    let store = a_store_with_profile(&double, "hsp402-del-honor", S3BackendProfile::Aws).await;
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
    assert!(
        double.conditional_requests_seen() >= 1,
        "the accredited profile sends the condition it declares: {acc}",
        acc = double.conditional_requests_seen()
    );
}

/// The control of the quarantine fixture, ACCREDITED path: both
/// conditions travel, the honored source condition refuses, the
/// original key stays, and the verdict is `NotApplied`.
#[tokio::test]
async fn an_accredited_quarantine_sends_the_conditions_and_an_honored_backend_refuses_it() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let client_of = double.client().await;
    let store = a_store_with_profile(&double, "hsp402-quar-honor", S3BackendProfile::Aws).await;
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
/// writer can be answered **409 Conflict** instead of 412. For an
/// accredited profile the condition travels; the refusal that means
/// "someone else holds the key" converges through the settle criterion
/// -- the pre-existing object is checked, and what does not add up is
/// repaired -- instead of dying as an unavailable store. 409 and 412
/// are one family; a timeout is NOT: it stays an ambiguous outcome and
/// is never settled as if the write had been refused.
#[tokio::test]
async fn a_backend_that_refuses_a_duplicate_with_409_conflict_is_not_an_unavailable_store() {
    let double = ConditionalDouble::with_conditions(Conditions::Conflict409);
    let store =
        a_store_with_profile(&double, "hsp402-conflict", S3BackendProfile::Localstack).await;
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
    assert!(
        double.conditional_requests_seen() >= 2,
        "both publications carried the accredited condition: {acc}",
        acc = double.conditional_requests_seen()
    );
    // And both carried the accredited part checksum too: the gate
    // withholds where the declaration withholds, and sends where it
    // accredits (P2-1).
    assert!(
        double.checksum_requests_seen() >= 2,
        "the accredited profile sends the Content-MD5 it declares: {cs}",
        cs = double.checksum_requests_seen()
    );
}

/// AC1 (the conservative session): the multipart publication of a
/// profile that accredits no destination condition converges all the
/// same -- the copy is unconditional and the destination is VERIFIED
/// afterwards: a corrupt object planted at the digest key is not
/// presented as a dedupe; it is repaired.
#[tokio::test]
async fn an_unaccredited_publish_verifies_the_destination_and_repairs_it() {
    let (double, store) = a_store("hsp402-publish").await;
    let bytes = vec![7u8; 8 * 1024]; // buffered, one part on the commit
    let digest = hodei_evidence::ContentDigest::of_bytes(&bytes);
    let key = store.the_key_of(&digest);
    double
        .client()
        .await
        .put_object()
        .bucket("hsp402-publish")
        .key(&key)
        .body(ByteStream::from_static(
            b"a corrupt body planted at the key",
        ))
        .send()
        .await
        .expect("el cuerpo ajeno se planta en la clave");
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("el contenido entra");
    session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion conservadora converge");
    store
        .verify(&digest)
        .await
        .expect("el destino quedo con el contenido, no con lo plantado");
    assert_eq!(
        double
            .current_bytes("hsp402-publish", &key)
            .expect("la clave"),
        bytes,
        "the planted corrupt object was repaired, not believed"
    );
    assert_eq!(
        double.conditional_requests_seen(),
        0,
        "the conservative publication sends no condition"
    );
    // The part checksum is gated by the same declaration: unaccredited,
    // no `Content-MD5` travels either -- a backend that would refuse the
    // header cannot kill the part with an unnamed error, and the bytes
    // remain governed by the commit's hasher (P2-1).
    assert_eq!(
        double.checksum_requests_seen(),
        0,
        "the conservative session sends no Content-MD5 either"
    );
}

/// AC1 (the conservative resume): a profile that accredits no
/// `multipart resume` refuses the resume BY NAME -- the capability
/// names itself, and the upload is redone. Half a truth is worse than
/// no resume.
#[tokio::test]
async fn an_unaccredited_resume_fails_closed_naming_the_capability() {
    let (_double, store) = a_store("hsp402-resume").await;
    let handle = format!("staging/{}-{:x}-{:x}\u{0}the-upload-id", 1, 2, 3);
    let error = match store.resume(&handle, 0).await {
        Ok(_session) => panic!("the unaccredited resume is refused"),
        Err(error) => error,
    };
    let reason = error.to_string();
    assert!(
        reason.contains("multipart resume"),
        "the refusal names the capability: {reason}"
    );
    assert!(
        reason.contains("unknown"),
        "the refusal names the declared state: {reason}"
    );
}

/// The conservative range: where the declaration accredits no `Range`,
/// the window is served by reading the whole object and slicing it in
/// process -- the same bytes, the same verdicts, and never a window
/// the backend decided to truncate.
#[tokio::test]
async fn an_unaccredited_range_reads_the_whole_object_and_slices_it() {
    let (_double, store) = a_store("hsp402-range").await;
    let bytes: Vec<u8> = (0..100u8).collect();
    let digest = store.put(&bytes).await.expect("la publicacion entra");
    let window = store
        .read_range(&digest, 10, 20)
        .await
        .expect("la ventana conservadora sale");
    assert_eq!(window, bytes[10..30], "the window is the declared window");
    let error = store
        .read_range(&digest, 10, 200)
        .await
        .expect_err("a window past the end is refused");
    assert!(
        matches!(
            error,
            hodei_hub::blob::BlobError::LengthMismatch { found: 90, .. }
        ),
        "the refusal says how much there is: {error:?}"
    );
}

/// The LocalStack bench, pinned by the shared harness: the profile
/// that declares `observed` must measure exactly what it declares.
/// Each probe is a real call; the coherence is asserted operation by
/// operation, and the report carries the measurement.
#[tokio::test]
async fn the_localstack_declaration_measures_what_it_declares() {
    let bucket = common::localstack::a_unique_bucket("hsp402-probes");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let declared = S3Capabilities::for_profile(S3BackendProfile::Localstack);

    let measurements = measure(&client, &bucket).await;
    let mut report = Vec::new();
    let mut disagreements = Vec::new();
    for (operation, measured) in &measurements {
        let expected = declared.accredits(*operation);
        if measured.honored != expected {
            disagreements.push(format!(
                "`{operation}`: declared {} (accredited={expected}), measured honored={}",
                declared.state(*operation).as_str(),
                measured.honored
            ));
        }
        report.push(format!(
            "| {} | {} | {} | {} |\n",
            operation,
            declared.state(*operation).as_str(),
            if measured.honored {
                "honored"
            } else {
                "not honored"
            },
            measured.detail
        ));
    }

    let commit = the_commit();
    let path = the_report_path();
    std::fs::create_dir_all(path.parent().expect("el informe tiene directorio"))
        .expect("el directorio del informe");
    std::fs::write(&path, the_report(&report, &commit)).expect("el informe se escribe");

    assert!(
        disagreements.is_empty(),
        "the LocalStack declaration and the bench disagree: the declaration \
         is the product's word and the measurement is the bench's; reconcile \
         the states in `capabilities.rs` (a capability the bench does not \
         honor is `unsupported`, observed as such) and re-run:\n  - {}",
        disagreements.join("\n  - ")
    );
}

/// One measured capability: whether the bench honors the operation,
/// and the detail the report carries.
struct Measured {
    honored: bool,
    detail: String,
}

/// The measurement battery: one real call per declared operation, in a
/// bucket exclusive to this run.
async fn measure(client: &Client, bucket: &str) -> Vec<(S3Operation, Measured)> {
    let mut out = Vec::new();
    let key = |name: &str| format!("hsp402/probes/{name}");

    // ConditionalPut: create-if-absent refuses a duplicate with 412.
    {
        let name = key("conditional-put");
        let first = client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"x"))
            .if_none_match("*")
            .send()
            .await;
        let second = client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"x"))
            .if_none_match("*")
            .send()
            .await;
        let honored = first.is_ok()
            && matches!(&second, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"));
        out.push((
            S3Operation::ConditionalPut,
            Measured {
                honored,
                detail: format!(
                    "first_put_ok={} second_refused_412={}",
                    first.is_ok(),
                    matches!(&second, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"))
                ),
            },
        ));
    }

    // ConditionalDelete: `If-Match` on the marked version refuses when
    // the version moved.
    {
        let name = key("conditional-delete");
        let etag = put_and_etag(client, bucket, &name, b"the marked version").await;
        client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"the unmarked rewrite"))
            .send()
            .await
            .expect("la version sin marcar se planta");
        let refused = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .if_match(etag)
            .send()
            .await;
        let honored = matches!(&refused, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"));
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::ConditionalDelete,
            Measured {
                honored,
                detail: format!("delete_if_match_refused_412={honored}"),
            },
        ));
    }

    // ConditionalCopySource: `copy-source-if-match` refuses when the
    // source version moved.
    {
        let source = key("copy-source");
        let destination = key("copy-source-dest");
        let etag = put_and_etag(client, bucket, &source, b"the source version").await;
        client
            .put_object()
            .bucket(bucket)
            .key(&source)
            .body(ByteStream::from_static(b"the unmarked rewrite"))
            .send()
            .await
            .expect("la version sin marcar se planta");
        let refused = client
            .copy_object()
            .bucket(bucket)
            .key(&destination)
            .copy_source(format!("{bucket}/{source}"))
            .copy_source_if_match(etag)
            .send()
            .await;
        let honored = matches!(&refused, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"));
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&source)
            .send()
            .await;
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&destination)
            .send()
            .await;
        out.push((
            S3Operation::ConditionalCopySource,
            Measured {
                honored,
                detail: format!("copy_source_if_match_refused_412={honored}"),
            },
        ));
    }

    // ConditionalCopyDestination: `If-None-Match` on the destination
    // refuses the second copy.
    {
        let source = key("copy-dest-source");
        let destination = key("copy-dest");
        client
            .put_object()
            .bucket(bucket)
            .key(&source)
            .body(ByteStream::from_static(b"the source"))
            .send()
            .await
            .expect("la fuente se guarda");
        let first = client
            .copy_object()
            .bucket(bucket)
            .key(&destination)
            .copy_source(format!("{bucket}/{source}"))
            .if_none_match("*")
            .send()
            .await;
        let second = client
            .copy_object()
            .bucket(bucket)
            .key(&destination)
            .copy_source(format!("{bucket}/{source}"))
            .if_none_match("*")
            .send()
            .await;
        let honored = first.is_ok()
            && matches!(&second, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"));
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&source)
            .send()
            .await;
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&destination)
            .send()
            .await;
        out.push((
            S3Operation::ConditionalCopyDestination,
            Measured {
                honored,
                detail: format!(
                    "first_copy_ok={} second_refused_412={}",
                    first.is_ok(),
                    matches!(&second, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"))
                ),
            },
        ));
    }

    // ConditionalMultipartComplete: `If-None-Match` on the complete
    // refuses when the destination key already holds an object.
    {
        let name = key("conditional-complete");
        client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"the destination holder"))
            .send()
            .await
            .expect("el objeto que ocupa la clave se guarda");
        let created = client
            .create_multipart_upload()
            .bucket(bucket)
            .key(&name)
            .send()
            .await
            .expect("el multipart abre");
        let upload_id = created.upload_id.expect("el id");
        let part = client
            .upload_part()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .part_number(1)
            .body(ByteStream::from(common::conformity::the_bulk(
                41,
                5 * 1024 * 1024,
            )))
            .send()
            .await
            .expect("el trozo entra");
        let refused = client
            .complete_multipart_upload()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .if_none_match("*")
            .multipart_upload(
                aws_sdk_s3::types::CompletedMultipartUpload::builder()
                    .parts(
                        aws_sdk_s3::types::CompletedPart::builder()
                            .part_number(1)
                            .set_e_tag(part.e_tag().map(String::from))
                            .build(),
                    )
                    .build(),
            )
            .send()
            .await;
        let honored = matches!(&refused, Err(error) if the_code(error).as_deref() == Some("PreconditionFailed"));
        let _ = client
            .abort_multipart_upload()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .send()
            .await;
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::ConditionalMultipartComplete,
            Measured {
                honored,
                detail: format!("complete_if_none_match_refused_412={honored}"),
            },
        ));
    }

    // MultipartResume: the parts of an open upload are listed.
    {
        let name = key("multipart-resume");
        let created = client
            .create_multipart_upload()
            .bucket(bucket)
            .key(&name)
            .send()
            .await
            .expect("el multipart abre");
        let upload_id = created.upload_id.expect("el id");
        client
            .upload_part()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .part_number(1)
            .body(ByteStream::from(vec![9u8; 1024]))
            .send()
            .await
            .expect("el trozo entra");
        let listed = client
            .list_parts()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .send()
            .await;
        let honored = listed.as_ref().map(|page| page.parts().len()).unwrap_or(0) == 1;
        let _ = client
            .abort_multipart_upload()
            .bucket(bucket)
            .key(&name)
            .upload_id(&upload_id)
            .send()
            .await;
        out.push((
            S3Operation::MultipartResume,
            Measured {
                honored,
                detail: format!("list_parts_ok={}", listed.is_ok()),
            },
        ));
    }

    // RangeRead: a window request serves exactly the window.
    {
        let name = key("range");
        client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from((0..10u8).collect::<Vec<u8>>()))
            .send()
            .await
            .expect("el cuerpo se guarda");
        let ranged = client
            .get_object()
            .bucket(bucket)
            .key(&name)
            .range("bytes=2-5")
            .send()
            .await;
        let bytes = match ranged {
            Ok(got) => got
                .body
                .collect()
                .await
                .map(|aggregate| aggregate.into_bytes().len())
                .ok(),
            Err(_) => None,
        };
        let honored = bytes == Some(4);
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::RangeRead,
            Measured {
                honored,
                detail: format!("window_served={bytes:?} expected=4"),
            },
        ));
    }

    // PartChecksum: a body with its valid `Content-MD5` is accepted.
    {
        let name = key("checksum");
        let body = b"checksummed body";
        use base64::Engine;
        use md5::Digest;
        let md5 = base64::engine::general_purpose::STANDARD
            .encode(md5::Md5::digest(body.as_slice()).as_slice());
        let accepted = client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(body))
            .content_md5(md5)
            .send()
            .await
            .is_ok();
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::PartChecksum,
            Measured {
                honored: accepted,
                detail: format!("put_with_content_md5_ok={accepted}"),
            },
        ));
    }

    // DigestStamp: the user metadata survives the write and is served.
    {
        let name = key("stamp");
        let stored = client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"stamped body"))
            .metadata("hodei-sha256", "a".repeat(64))
            .send()
            .await
            .is_ok();
        let served = client
            .head_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await
            .ok()
            .and_then(|head| {
                head.metadata()
                    .and_then(|items| items.get("hodei-sha256").cloned())
            });
        let honored = stored && served.as_deref() == Some("a".repeat(64).as_str());
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::DigestStamp,
            Measured {
                honored,
                detail: format!("stamp_served={served:?}"),
            },
        ));
    }

    // VersionMarker: every object carries an ETag to condition on.
    {
        let name = key("marker");
        client
            .put_object()
            .bucket(bucket)
            .key(&name)
            .body(ByteStream::from_static(b"marked body"))
            .send()
            .await
            .expect("el cuerpo se guarda");
        let head = client.head_object().bucket(bucket).key(&name).send().await;
        let honored = head
            .as_ref()
            .map(|answer| answer.e_tag().is_some())
            .unwrap_or(false);
        let _ = client
            .delete_object()
            .bucket(bucket)
            .key(&name)
            .send()
            .await;
        out.push((
            S3Operation::VersionMarker,
            Measured {
                honored,
                detail: format!("etag_served={}", honored),
            },
        ));
    }
    out
}

/// Puts one body and returns the ETag the server served for it.
async fn put_and_etag(client: &Client, bucket: &str, key: &str, body: &[u8]) -> String {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(body.to_vec()))
        .send()
        .await
        .expect("el cuerpo se guarda");
    client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .expect("el head sale")
        .e_tag
        .expect("el etag")
        .to_string()
}

/// The commit of the product that ran the probes: the report is
/// stamped with it, best effort.
fn the_commit() -> String {
    let answer = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    match answer {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => "unknown (no git in the tree that ran this test)".to_string(),
    }
}

/// The path of the declaration report.
fn the_report_path() -> std::path::PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("uat")
        .join("hsp402-s3-capabilities.md")
}

/// The declaration report, in the language of the product.
fn the_report(localstack_rows: &[String], commit: &str) -> String {
    use S3Operation as Op;
    let profiles = [
        S3BackendProfile::Aws,
        S3BackendProfile::Garage,
        S3BackendProfile::Rustfs,
        S3BackendProfile::Seaweedfs,
        S3BackendProfile::Ceph,
        S3BackendProfile::Localstack,
        S3BackendProfile::Unknown,
    ];
    let operations = [
        Op::ConditionalPut,
        Op::ConditionalMultipartComplete,
        Op::ConditionalCopyDestination,
        Op::ConditionalCopySource,
        Op::ConditionalDelete,
        Op::MultipartResume,
        Op::RangeRead,
        Op::PartChecksum,
        Op::DigestStamp,
        Op::VersionMarker,
    ];
    let mut report = String::new();
    report.push_str("# Matriz declarada de capacidades S3 — informe de selección (HSP-402)\n\n");
    report.push_str(&format!(
        "- Fecha de la declaración: `{DECLARATION_DATE}`\n- Commit del producto que ejecutó las sondas: `{commit}`\n- Banco observado: `localstack/localstack:4.14` (contenedor propio de la lane)\n\n"
    ));
    report.push_str(
        "**Lo que este informe certifica y lo que no.** La matriz es la \
         palabra del producto sobre cada familia de backend: cada estado \
         `documented` cita la documentación del backend para la versión \
         declarada y cada `observed` está medido por una suite de este \
         workspace contra el banco fijado (las sondas de esta suite). \
         `unknown` NO es `false` ni es un pase: la tienda toma el camino \
         conservador en esa operación y el arranque lo informa. Las \
         sondas de LocalStack se ejecutaron en la corrida que generó este \
         informe; las familias externas (AWS documentado, Garage, RustFS \
         histórico, SeaweedFS y Ceph sin auditar) NO se midieron aquí: su \
         estado cita su fuente.\n\n",
    );
    report.push_str("## La matriz (operación × familia, estado)\n\n");
    report.push_str(
        "| Operación | aws | garage | rustfs | seaweedfs | ceph | localstack | unknown |\n",
    );
    report.push_str("|---|---|---|---|---|---|---|---|\n");
    for operation in operations {
        report.push('|');
        report.push_str(&format!(" {} |", operation.as_str()));
        for profile in profiles {
            let matrix = S3Capabilities::for_profile(profile);
            report.push_str(&format!(" {} |", matrix.state(operation).as_str()));
        }
        report.push('\n');
    }
    report.push_str("\n## La fuente y la fecha de cada familia\n\n");
    report.push_str("| Familia | Fuente de la declaración | Fecha |\n");
    report.push_str("|---|---|---|\n");
    for profile in profiles {
        let matrix = S3Capabilities::for_profile(profile);
        report.push_str(&format!(
            "| `{}` | {} | {} |\n",
            profile.name(),
            matrix.the_source(),
            matrix.the_declaration_date()
        ));
    }
    report.push_str("\n## Lo que la tienda hace cuando la operación NO está acreditada\n\n");
    report.push_str(
        "| Operación | Camino conservador |\n|---|---|\n\
         | ConditionalPut | PUT simple sin condición; el CAS repara lo que no cuadra (settle), sin acreditar create-if-absent |\n\
         | ConditionalMultipartComplete | Complete sin condición; el destino se VERIFICA después (settle) y se repara si no es el contenido |\n\
         | ConditionalCopyDestination | Copia sin condición; el destino se VERIFICA después (settle) |\n\
         | ConditionalCopySource | Cuarentena sin soltar la clave original: copia sin condición al nombre de cuarentena y veredicto `NotApplied` |\n\
         | ConditionalDelete | `supports_conditional_delete = false`: el recolector se limita (HSP-192); el borrado condicional devuelve `NotApplied` sin tocar |\n\
         | MultipartResume | El resume falla cerrado nombrando la capacidad; la subida se rehace |\n\
         | RangeRead | Lectura completa y troceado en proceso; mismos veredictos de longitud |\n\
         | PartChecksum | No se envía `Content-MD5`; la integridad la decide el digest del commit |\n\
         | DigestStamp | El sello `hodei-sha256` no se fia: el preexistente se lee (hasta el techo) o se repara |\n\
         | VersionMarker | `head_marker` falla cerrado nombrando la capacidad; el recolector no condiciona a ciegas |\n\n",
    );
    report.push_str("## La medición del banco LocalStack 4.14 (esta ejecución)\n\n");
    report.push_str("| Operación | Declarado | Medido | Detalle |\n");
    report.push_str("|---|---|---|---|\n");
    for row in localstack_rows {
        report.push_str(row);
    }
    report.push_str(
        "\nLas familias externas no se midieron aquí: AWS se acredita por su \
         documentación (condicionales en PutObject, CompleteMultipartUpload y \
         CopyObject; `If-Match` en DeleteObject con 412 y 409 documentados), \
         Garage v2 por su página de compatibilidad (multipart implementado; \
         versionado y Object Lock ausentes, que NO se prometen; los \
         condicionales quedan `unknown`), RustFS por la batería HSP-139 \
         contra la imagen fijada por digest, y SeaweedFS/Ceph quedan sin \
         auditar: `unknown` no es falso ni es un pase.\n",
    );
    report
}
