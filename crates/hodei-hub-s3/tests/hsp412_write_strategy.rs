//! HSP-412 — the write strategy: small PUT, direct multipart or safe
//! staging.
//!
//! ROJO determinista (NO ENTREGA at the commit that introduces this
//! file). The falsable question of the task: **can a direct publication
//! be activated today without the complete digest or a really supported
//! final condition?** The clauses measured here, all deterministic:
//!
//! - A **small** write session creates a multipart upload today: `begin`
//!   calls `CreateMultipartUpload` before the first byte, so every
//!   publication --an empty one included-- pays the staging upload, the
//!   complete and the copy (three operations where one conditional PUT
//!   suffices), and the empty object leaves an upload alive until the
//!   Drop aborts it. The strategy of HSP-412 routes content under the
//!   small threshold to ONE conditional PUT, and the suite holds the
//!   route to its word: no multipart upload may exist in the bucket
//!   because of a small write.
//! - Opening a session touches the object store today: with a store
//!   whose client has nowhere to go, `begin` still fails, which proves
//!   the staging upload is created eagerly, off-budget decisions
//!   included. Opening a session is a LOCAL decision (budget admission,
//!   HSP-403); the store is touched when the first part flies.
//!
//! The lane is this suite's own: `HSP116_S3_CONTAINER` names the
//! LocalStack container of the run, so the battery never tramples
//! another lane's server.

mod common;

use aws_sdk_s3::Client;
use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

/// Every multipart upload alive in the bucket, whatever prefix it lives
/// under: a small write must not leave one anywhere, staging or not.
async fn the_multipart_uploads(client: &Client, bucket: &str) -> usize {
    let mut total = 0usize;
    let mut key_marker: Option<String> = None;
    loop {
        let mut request = client
            .list_multipart_uploads()
            .bucket(bucket)
            .max_uploads(1000);
        if let Some(marker) = &key_marker {
            request = request.key_marker(marker);
        }
        let page = request
            .send()
            .await
            .expect("el listado de uploads en curso responde");
        total += page.uploads().len();
        if page.is_truncated() != Some(true) {
            break;
        }
        key_marker = page.next_key_marker.map(|value| value.to_string());
        if key_marker.is_none() {
            break;
        }
    }
    total
}

/// A client with nowhere to go: no endpoint, no region, no credentials.
/// Whatever it touches fails; that is the point -- a `begin` that
/// succeeds over it proves the session opened without the store.
fn an_offline_client() -> Client {
    aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build(),
    )
}

/// Opening a write session is a LOCAL decision: the budget admission and
/// the routing shape do not need the object store, and the first byte
/// decides what flies. Today `begin` creates the staging upload eagerly,
/// so this fails over an endpoint-less client.
#[tokio::test]
async fn opening_a_session_touches_no_object_store() {
    let store = S3BlobStore::new(
        an_offline_client(),
        S3BlobConfig::new("offline-bucket").with_profile(S3BackendProfile::Unknown),
    )
    .expect("el almacen abre sin red");
    let session = store
        .begin()
        .await
        .expect("abrir la sesion no toca el almacen de objetos");
    assert_eq!(session.bytes_written(), 0);
}

/// A small write publishes with ONE conditional PUT and no multipart
/// upload at all: the upload is never created, before or after the
/// commit.
#[tokio::test]
async fn a_small_write_creates_no_multipart_upload() {
    let bucket = common::localstack::a_unique_bucket("hsp412-small");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let store = common::localstack::a_store(&bucket).await;

    let bytes = b"small content of the write strategy".to_vec();
    let expectation = CommitExpectation::of(&bytes);
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("el trozo entra");

    assert_eq!(
        the_multipart_uploads(&client, &bucket).await,
        0,
        "una escritura pequena no crea ningun multipart upload, ni antes del commit"
    );

    let digest = session
        .commit(expectation.clone())
        .await
        .expect("la publicacion pequena converge");
    assert_eq!(digest, expectation.digest);
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica por su digest");

    assert_eq!(
        the_multipart_uploads(&client, &bucket).await,
        0,
        "y tampoco queda ningun upload detras del commit"
    );
}

/// An empty write is the smallest small write there is: one conditional
/// PUT of an empty body, no multipart upload ever.
#[tokio::test]
async fn an_empty_write_creates_no_multipart_upload() {
    let bucket = common::localstack::a_unique_bucket("hsp412-empty");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let store = common::localstack::a_store(&bucket).await;

    let expectation = CommitExpectation::of(&[]);
    let mut session = store.begin().await.expect("la sesion abre");

    assert_eq!(
        the_multipart_uploads(&client, &bucket).await,
        0,
        "un contenido vacio no crea ningun multipart upload"
    );

    let digest = session
        .commit(expectation.clone())
        .await
        .expect("la publicacion vacia converge");
    assert_eq!(digest, expectation.digest);
    store
        .verify(&digest)
        .await
        .expect("el vacio publicado se verifica");

    assert_eq!(
        the_multipart_uploads(&client, &bucket).await,
        0,
        "sin uploads sobrevivientes tras el commit"
    );
}
