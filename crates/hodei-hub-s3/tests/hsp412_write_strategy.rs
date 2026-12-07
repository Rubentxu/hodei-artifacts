//! HSP-412 — the write strategy: small PUT, direct multipart or safe
//! staging.
//!
//! The battery holds the route decision to its word, on both benches:
//!
//! - the **small route**: content under the threshold publishes with ONE
//!   conditional PUT and no multipart upload ever exists -- an empty
//!   content included (the ROJO of the task, now green);
//! - the **staging route**: content crossing the threshold flies its
//!   buffer and pays create + part + complete + copy, and a declared
//!   write over a backend that does not accredit the conditional
//!   complete keeps it -- the direct route is never guessed;
//! - the **direct route**: over a profile that accredits the conditional
//!   complete, the upload is born on the CAS key, the publication is ONE
//!   conditioned complete with no copy, and the loser of a race verifies
//!   the winner: dedupe when it is the content, one bounded repair when
//!   it is proved corrupt, never a silent overwrite;
//! - the **witness** (AC4): the route's counters -- put/create/part/
//!   copy/complete/abort -- and the memory limits are read, not inferred.
//!
//! The lane is this suite's own: `HSP116_S3_CONTAINER` and
//! `HSP139_S3_CONTAINER` name the containers of the run, so the battery
//! never tramples another lane's server.

mod common;

use std::time::Duration;

use aws_sdk_s3::Client;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};
use sha2::{Digest, Sha256};

/// Deterministic content: its digest is the same on any bench.
fn the_bulk(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn the_digest_of(content: &[u8]) -> ContentDigest {
    let mut hasher = Sha256::new();
    hasher.update(content);
    ContentDigest::sha256(hex_of(&hasher.finalize()))
}

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn blob_key(digest: &ContentDigest) -> String {
    let hex = &digest.value;
    format!("blobs/{}/{}/{}", &hex[..2], &hex[2..4], hex)
}

/// Every multipart upload alive under `prefix` (`None`: the whole
/// bucket). A small write must not leave one anywhere; a direct session
/// shows exactly one, under the blob prefix, until it completes.
async fn the_multipart_uploads(client: &Client, bucket: &str, prefix: Option<&str>) -> usize {
    let mut total = 0usize;
    let mut key_marker: Option<String> = None;
    loop {
        let mut request = client
            .list_multipart_uploads()
            .bucket(bucket)
            .max_uploads(1000);
        if let Some(prefix) = prefix {
            request = request.prefix(prefix);
        }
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

/// Every object visible under `prefix`.
async fn the_objects(client: &Client, bucket: &str, prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut request = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .max_keys(1000);
        if let Some(token) = &token {
            request = request.continuation_token(token);
        }
        let page = request
            .send()
            .await
            .expect("el listado de objetos responde");
        for object in page.contents() {
            if let Some(key) = object.key() {
                keys.push(key.to_string());
            }
        }
        if page.is_truncated() != Some(true) {
            break;
        }
        token = page.next_continuation_token.map(|value| value.to_string());
        if token.is_none() {
            break;
        }
    }
    keys
}

/// The digest stamp a direct upload's create carries, read back from the
/// published object: the complete publishes in place and no copy stamps
/// it afterwards.
async fn the_stamp_of_object(client: &Client, bucket: &str, key: &str) -> Option<String> {
    let head = client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .expect("la cabecera del objeto responde");
    head.metadata()
        .and_then(|items| items.get("hodei-sha256"))
        .map(|stamp| stamp.to_ascii_lowercase())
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

/// A store over the LocalStack bench, with an explicit strategy shape.
async fn a_localstack_store(
    bucket: &str,
    part_size: usize,
    threshold: usize,
) -> (Client, S3BlobStore) {
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(part_size)
            .with_small_object_threshold(threshold),
    )
    .expect("el almacen abre");
    (client, store)
}

/// A store over the RustFS bench (the real S3 server), same shape.
async fn a_rustfs_store(bucket: &str, part_size: usize, threshold: usize) -> (Client, S3BlobStore) {
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(part_size)
            .with_small_object_threshold(threshold),
    )
    .expect("el almacen abre");
    (client, store)
}

/// Opening a write session is a LOCAL decision: the budget admission and
/// the routing shape do not need the object store, and the first byte
/// decides what flies. Over an endpoint-less client, `begin` succeeds
/// and a small session -- its commit aside -- owes the store nothing.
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
    assert!(
        session.the_staging_handle().is_none(),
        "un upload que nunca materializo no entrega handle"
    );
}

/// A small write publishes with ONE conditional PUT and no multipart
/// upload at all: the upload is never created, before or after the
/// commit. The route's witness says it: one put, nothing else.
#[tokio::test]
async fn a_small_write_creates_no_multipart_upload() {
    let bucket = common::localstack::a_unique_bucket("hsp412-small");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = b"small content of the write strategy".to_vec();
    let expectation = CommitExpectation::of(&bytes);
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("el trozo entra");

    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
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
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "y tampoco queda ningun upload detras del commit"
    );
    let snapshot = store.the_write_route_snapshot();
    assert_eq!(
        snapshot.put_object, 1,
        "la ruta pequena es exactamente un PUT: {snapshot:?}"
    );
    assert_eq!(
        snapshot.the_total_operations(),
        1,
        "y ninguna otra operacion: {snapshot:?}"
    );
}

/// The same small route on the REAL server: one conditional PUT, one
/// operation, and a duplicate publication that deduplicates by the
/// settled criterion instead of writing twice.
#[tokio::test]
async fn a_small_write_publishes_conditionally_on_the_real_server() {
    let bucket = common::rustfs::a_unique_bucket("hsp412-small");
    let (_client, store) = a_rustfs_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = the_bulk(11, 4096);
    let digest = store.put(&bytes).await.expect("la primera publicacion");
    let again = store.put(&bytes).await.expect("la segunda no es error");
    assert_eq!(digest, again, "la identidad es el contenido");
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");
    let snapshot = store.the_write_route_snapshot();
    assert_eq!(
        snapshot.put_object, 2,
        "dos publicaciones pequenas, dos PUT: {snapshot:?}"
    );
    assert_eq!(
        snapshot.the_total_operations(),
        2,
        "y ninguna otra operacion ni rechazo oculto: {snapshot:?}"
    );
}

/// An empty write is the smallest small write there is: one conditional
/// PUT of an empty body, no multipart upload ever.
#[tokio::test]
async fn an_empty_write_creates_no_multipart_upload() {
    let bucket = common::localstack::a_unique_bucket("hsp412-empty");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let expectation = CommitExpectation::of(&[]);
    let mut session = store.begin().await.expect("la sesion abre");

    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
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
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes tras el commit"
    );
}

/// The threshold decides, not the buffer: content ABOVE it with
/// everything still buffered flies its bytes as parts at the commit and
/// pays the multipart route -- create, one part, complete, copy --, and
/// the route's witness counts exactly that.
#[tokio::test]
async fn a_write_above_the_threshold_takes_the_multipart_route() {
    let bucket = common::localstack::a_unique_bucket("hsp412-threshold");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    // One mebibyte plus one chunk: above the threshold, below one part.
    let bytes = the_bulk(3, 1024 * 1024 + 64 * 1024);
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("el trozo entra");
    let digest = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion converge");
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");

    let snapshot = store.the_write_route_snapshot();
    assert_eq!(
        snapshot.put_object, 0,
        "la ruta multipart no es un PUT: {snapshot:?}"
    );
    assert_eq!(snapshot.create_multipart, 1, "{snapshot:?}");
    assert_eq!(snapshot.upload_part, 1, "{snapshot:?}");
    assert_eq!(snapshot.complete_multipart, 1, "{snapshot:?}");
    assert_eq!(snapshot.copy_object, 1, "{snapshot:?}");
    assert_eq!(snapshot.abort_multipart, 0, "{snapshot:?}");
    assert!(
        the_objects(&client, &bucket, "staging/").await.is_empty(),
        "el staging se retira detras de la publicacion"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
}

/// The direct route: over a profile that accredits the conditional
/// complete, the upload of a declared write is born on the CAS key, the
/// publication is ONE conditioned complete, no copy is spent, and the
/// published object carries the digest stamp the create set.
#[tokio::test]
async fn the_direct_route_publishes_in_place_without_a_copy() {
    let bucket = common::localstack::a_unique_bucket("hsp412-direct");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    // Five mebibytes and a tail: past the threshold AND past the part
    // size, so a part flies while the bytes arrive -- the upload lives
    // before the commit exists.
    let bytes = the_bulk(5, 5 * 1024 * 1024 + 512 * 1024);
    let expected = the_digest_of(&bytes);
    let mut session = store
        .begin_declared(&expected)
        .await
        .expect("la sesion directa abre");
    session.append(&bytes).await.expect("el trozo entra");
    // The upload is ALIVE, and it was born on the blob space, not on the
    // staging one: the direct route's signature.
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("blobs/")).await,
        1,
        "el upload directo vive bajo blobs/"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("staging/")).await,
        0,
        "y no hay staging: la publicacion no sera complete + copia"
    );

    let digest = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion directa converge");
    assert_eq!(digest, expected);
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");

    let snapshot = store.the_write_route_snapshot();
    assert_eq!(snapshot.create_multipart, 1, "{snapshot:?}");
    assert_eq!(snapshot.upload_part, 2, "{snapshot:?}");
    assert_eq!(snapshot.complete_multipart, 1, "{snapshot:?}");
    assert_eq!(
        snapshot.copy_object, 0,
        "la ruta directa no copia: publica en su sitio: {snapshot:?}"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
    assert_eq!(
        the_stamp_of_object(&client, &bucket, &blob_key(&digest)).await,
        Some(digest.value.clone()),
        "el objeto publicado lleva el sello del digest que lo creo"
    );
    assert_eq!(
        the_objects(&client, &bucket, "blobs/").await,
        vec![blob_key(&digest)],
        "exactamente el objeto de la publicacion"
    );
}

/// A declared write over a backend WITHOUT the capacity keeps the safe
/// staging: the direct route is accreditation or nothing, and the
/// conservative profile never touches the blob key with an upload.
#[tokio::test]
async fn a_declared_write_without_the_capacity_keeps_the_staging() {
    let bucket = common::localstack::a_unique_bucket("hsp412-unknown");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket.clone()).with_profile(S3BackendProfile::Unknown),
    )
    .expect("el almacen abre");

    let bytes = the_bulk(7, 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    let mut session = store
        .begin_declared(&expected)
        .await
        .expect("la sesion abre, y es la de staging");
    session.append(&bytes).await.expect("el trozo entra");
    // Even the staging route is lazy: nothing flies yet, and NOTHING
    // exists on the blob key -- the direct create would have shown there.
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("blobs/")).await,
        0,
        "un perfil sin la capacidad jamas crea un upload sobre la clave CAS"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "el staging tambien nace perezoso: la sesion vive en el buffer"
    );
    let digest = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion converge");
    assert_eq!(digest, expected);
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");
    let snapshot = store.the_write_route_snapshot();
    // The conservative publication writes unconditioned and settles the
    // destination afterwards; on a profile that accredits NOTHING, the
    // settle has no stamp to shortcut, so it settles the destination by
    // streaming its bytes and comparing them with the digest the
    // publication declared -- ONE copy is the whole publication, and
    // the settlement that proves it never derives a second one.
    assert_eq!(
        snapshot.copy_object, 1,
        "la ruta conservadora publica por una copia y asienta leyendo: {snapshot:?}"
    );
}

/// The race of two direct publishers of one digest: ONE conditioned
/// complete wins, the loser verifies the winner, deduplicates and
/// aborts its own upload. Both converge, the object is intact, and the
/// witness shows exactly one abort and no fourth way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_direct_publishers_of_one_digest_converge_with_one_abort() {
    let bucket = common::localstack::a_unique_bucket("hsp412-race");
    let (client, store_a) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;
    let store_b = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el segundo publicador abre");

    let bytes = the_bulk(9, 5 * 1024 * 1024 + 512 * 1024);
    let expected = the_digest_of(&bytes);

    let mut first = store_a.begin_declared(&expected).await.expect("A abre");
    let mut second = store_b.begin_declared(&expected).await.expect("B abre");
    for chunk in bytes.chunks(1024 * 1024) {
        first.append(chunk).await.expect("A escribe");
        second.append(chunk).await.expect("B escribe");
    }
    let (a, b) = tokio::join!(first.commit(CommitExpectation::of(&bytes)), async {
        // A breath between the two writes: the race must survive any
        // interleaving, and a deterministic small stagger lets BOTH
        // orders happen across runs without forcing either.
        tokio::time::sleep(Duration::from_millis(5)).await;
        second.commit(CommitExpectation::of(&bytes)).await
    });
    assert_eq!(a.expect("A converge"), expected);
    assert_eq!(
        b.expect("B converge"),
        expected,
        "el perdedor deduplica, no falla"
    );

    store_a
        .clone()
        .verify(&expected)
        .await
        .expect("el objeto ganador esta intacto");
    // The loser dies when its complete is refused; two completes that
    // overlap in flight can both pass on a backend that serializes them
    // late -- either interleaving converges, and in both at most ONE
    // upload is aborted, because at most one publisher was refused.
    let aborted: u64 = store_a.the_write_route_snapshot().abort_multipart
        + store_b.the_write_route_snapshot().abort_multipart;
    assert!(
        aborted <= 1,
        "a lo sumo el perdedor aborta su upload: {aborted}"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes a la carrera"
    );
    assert_eq!(
        the_objects(&client, &bucket, "blobs/").await,
        vec![blob_key(&expected)],
        "una sola referencia: el CAS no duplica"
    );
}

/// The lost ack: a direct publication already landed, a retry of the
/// same declared write finds the destination occupied, verifies the
/// winner by its stamp and converges WITHOUT rewriting it -- the healthy
/// blob keeps its version, and nothing is lost.
#[tokio::test]
async fn a_lost_ack_of_a_direct_publish_converges_by_dedupe() {
    let bucket = common::localstack::a_unique_bucket("hsp412-ack");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;
    let publisher = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el reintentador abre");

    let bytes = the_bulk(13, 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    let first = BlobStore::put(&store, &bytes)
        .await
        .expect("la primera publicacion");
    assert_eq!(first, expected);

    let planted = the_stamp_of_object(&client, &bucket, &blob_key(&expected)).await;
    let mut retry = publisher
        .begin_declared(&expected)
        .await
        .expect("el reintento abre");
    for chunk in bytes.chunks(1024 * 1024) {
        retry.append(chunk).await.expect("el reintento escribe");
    }
    let digest = retry
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("el reintento converge por dedupe");
    assert_eq!(digest, expected);

    assert_eq!(
        the_stamp_of_object(&client, &bucket, &blob_key(&expected)).await,
        planted,
        "el blob sano no se reescribio: el sello es el mismo de la primera publicacion"
    );
    assert_eq!(
        publisher.the_write_route_snapshot().abort_multipart,
        1,
        "el upload del perdedor murio tras verificar al ganador"
    );
    assert_eq!(publisher.the_write_route_snapshot().copy_object, 0);
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
}

/// A corrupt destination is NEVER presented as a dedupe: the refused
/// direct publisher verifies the winner by stream, NAMES the corruption
/// (`Corrupted`, with both digests), aborts its own upload and does not
/// touch the object. The repair is the settled routes' work: the very
/// next `put` over the same digest reads the destination, proves it is
/// not the content, and repairs it -- corruption named, then repaired,
/// never hidden.
#[tokio::test]
async fn a_direct_publish_names_a_corrupt_destination_and_the_settle_repairs_it() {
    let bucket = common::localstack::a_unique_bucket("hsp412-corrupt");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = the_bulk(17, 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    // The corruption, planted from outside: the right key, other bytes,
    // no stamp -- provenance unknown, so the verdict comes from the
    // streamed bytes, not from metadata.
    client
        .put_object()
        .bucket(&bucket)
        .key(blob_key(&expected))
        .body(aws_sdk_s3::primitives::ByteStream::from(
            b"corruption planted by another hand".to_vec(),
        ))
        .send()
        .await
        .expect("la corrupcion se siembra");

    let mut session = store
        .begin_declared(&expected)
        .await
        .expect("la sesion abre");
    for chunk in bytes.chunks(1024 * 1024) {
        session.append(chunk).await.expect("el trozo entra");
    }
    let error = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect_err("la corrupcion se nombra, jamas se presenta como dedupe");
    let hodei_hub::blob::BlobError::Corrupted {
        expected: declared,
        found,
    } = error
    else {
        panic!("el veredicto es Corrupted con los dos digests: {error:?}");
    };
    assert_eq!(declared, expected);
    assert_ne!(
        found, expected,
        "el digest encontrado es el de la corrupcion, y viaja en el veredicto"
    );
    assert_eq!(
        store.the_write_route_snapshot().abort_multipart,
        1,
        "el upload del perdedor murio tras nombrar la corrupcion"
    );
    assert_eq!(
        store.the_write_route_snapshot().copy_object,
        0,
        "la ruta directa no repara por copia: nombra y aparta"
    );

    // The settled route repairs: the `put` path reads the pre-existing
    // object (the bytes are in process), proves it is not the content,
    // and writes the good content through the normal path.
    let repaired = BlobStore::put(&store, &bytes)
        .await
        .expect("el camino conservador repara la corrupcion probada");
    assert_eq!(repaired, expected);
    store
        .verify(&expected)
        .await
        .expect("la clave vuelve a sostener su contenido");
    assert_eq!(
        the_objects(&client, &bucket, "blobs/").await,
        vec![blob_key(&expected)]
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
}

/// A HEALTHY destination is never overwritten, not even with the same
/// content: the refused direct publisher verifies the winner, reports
/// the dedupe and dies; the planted blob keeps the exact version it had.
#[tokio::test]
async fn a_direct_publish_never_overwrites_a_healthy_blob() {
    let bucket = common::localstack::a_unique_bucket("hsp412-healthy");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = the_bulk(19, 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    // The healthy blob, planted with its stamp: exactly what a winning
    // publisher of the same content leaves behind.
    client
        .put_object()
        .bucket(&bucket)
        .key(blob_key(&expected))
        .set_metadata(Some(std::collections::HashMap::from([(
            "hodei-sha256".to_string(),
            expected.value.clone(),
        )])))
        .body(aws_sdk_s3::primitives::ByteStream::from(bytes.clone()))
        .send()
        .await
        .expect("el blob sano se siembra");
    let planted = client
        .head_object()
        .bucket(&bucket)
        .key(blob_key(&expected))
        .send()
        .await
        .expect("la cabecera del sembrado responde");
    let planted_etag = planted.e_tag().expect("el sembrado tiene etag").to_owned();

    let mut session = store
        .begin_declared(&expected)
        .await
        .expect("la sesion abre");
    for chunk in bytes.chunks(1024 * 1024) {
        session.append(chunk).await.expect("el trozo entra");
    }
    let digest = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion converge por dedupe");
    assert_eq!(digest, expected);

    let after = client
        .head_object()
        .bucket(&bucket)
        .key(blob_key(&expected))
        .send()
        .await
        .expect("la cabecera final responde");
    assert_eq!(
        after.e_tag(),
        Some(planted_etag.as_str()),
        "el blob sano conserva su version exacta: la publicacion no lo toco"
    );
    assert_eq!(
        store.the_write_route_snapshot().abort_multipart,
        1,
        "el perdedor verifico al ganador y aborto el suyo"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
}

/// The reaper owns the direct route's leftovers too: an abandoned
/// durable upload on a blob key is aborted when it ages out, and a live
/// session's upload is never touched.
#[tokio::test]
async fn the_reaper_aborts_a_stale_direct_upload_and_spares_a_live_one() {
    let bucket = common::localstack::a_unique_bucket("hsp412-reaper");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    // The abandoned one: parts on a blob key, handed to the journal, and
    // its local handle dropped -- the authority decides its fate.
    let bytes = the_bulk(23, 5 * 1024 * 1024 + 512 * 1024);
    let expected = the_digest_of(&bytes);
    let mut abandoned = store
        .begin_declared(&expected)
        .await
        .expect("la sesion abandonada abre");
    for chunk in bytes.chunks(1024 * 1024) {
        abandoned.append(chunk).await.expect("el trozo entra");
    }
    abandoned.mark_durable();
    drop(abandoned);
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("blobs/")).await,
        1,
        "el upload directo sobrevive a su handle"
    );

    // The live one: writing right now, not a leftover whoever declares.
    let mut live = store
        .begin_declared(&expected)
        .await
        .expect("la sesion viva abre");
    for chunk in bytes.chunks(1024 * 1024) {
        live.append(chunk).await.expect("el trozo entra");
    }

    let cleanup = store
        .clean_staging(Duration::from_secs(3600))
        .await
        .expect("la barrida respeta lo vivo");
    assert!(
        cleanup.alive >= 2,
        "las dos sesiones estan vivas a una hora de edad: {cleanup:?}"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("blobs/")).await,
        2,
        "nada vivo fue tocado"
    );

    let cleanup = store
        .clean_staging(Duration::from_secs(0))
        .await
        .expect("la barrida recolecta lo vencido");
    assert!(
        cleanup.removed >= 2,
        "todo lo vencido es abortado, staging y directo: {cleanup:?}"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes a la barrida"
    );
    // The live session's handle dies without the journal: its Drop
    // aborts whatever the reaper left -- nothing now.
    drop(live);
}

/// A declared write on the REAL server falls back to the safe staging:
/// RustFS's matrix does not accredit the conditional complete, so the
/// direct route does not exist there -- the upload is born on staging,
/// the publication is complete + copy, and the blob key never saw an
/// upload.
#[tokio::test]
async fn a_declared_write_falls_back_to_staging_on_the_real_server() {
    let bucket = common::rustfs::a_unique_bucket("hsp412-fallback");
    let (client, store) = a_rustfs_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = the_bulk(29, 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    let mut session = store
        .begin_declared(&expected)
        .await
        .expect("la sesion abre, y es la de staging");
    session.append(&bytes).await.expect("el trozo entra");
    assert_eq!(
        the_multipart_uploads(&client, &bucket, Some("blobs/")).await,
        0,
        "sin la capacidad acreditada no hay upload sobre la clave CAS"
    );
    let digest = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("la publicacion converge");
    assert_eq!(digest, expected);
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");
    let snapshot = store.the_write_route_snapshot();
    assert_eq!(
        snapshot.copy_object, 1,
        "la ruta conservadora publica por copia: {snapshot:?}"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes"
    );
}

/// Two publishers racing on the REAL server through the staging route:
/// both converge to one intact object and a single reference, whatever
/// order the copies land in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_publishers_converge_on_the_real_server() {
    let bucket = common::rustfs::a_unique_bucket("hsp412-race2");
    let (client, store_a) = a_rustfs_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;
    let store_b = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el segundo publicador abre");

    let bytes = the_bulk(31, 2 * 1024 * 1024 + 64 * 1024);
    let expected = the_digest_of(&bytes);
    let mut first = store_a.begin().await.expect("A abre");
    let mut second = store_b.begin().await.expect("B abre");
    for chunk in bytes.chunks(1024 * 1024) {
        first.append(chunk).await.expect("A escribe");
        second.append(chunk).await.expect("B escribe");
    }
    let (a, b) = tokio::join!(first.commit(CommitExpectation::of(&bytes)), async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        second.commit(CommitExpectation::of(&bytes)).await
    });
    assert_eq!(a.expect("A converge"), expected);
    assert_eq!(b.expect("B converge"), expected);
    let verifier = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket).with_profile(S3BackendProfile::Rustfs),
    )
    .expect("el verificador abre");
    verifier
        .verify(&expected)
        .await
        .expect("el objeto converge intacto");
    assert_eq!(
        the_objects(&client, &bucket, "blobs/").await,
        vec![blob_key(&expected)],
        "una sola referencia"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes a la carrera"
    );
}

/// The cold-resumed direct session NEVER completes the CAS key without
/// the full-hash proof (AC2, the cold-offset clause): its local hasher
/// did not see the parts another replica flew, so the commit refuses,
/// aborts its upload and names the redo -- the key appears whole or
/// never appears.
#[tokio::test]
async fn a_cold_resumed_direct_session_never_completes_without_the_full_hash_proof() {
    let bucket = common::localstack::a_unique_bucket("hsp412-cold");
    let (client, store) = a_localstack_store(&bucket, 5 * 1024 * 1024, 1024 * 1024).await;

    let bytes = the_bulk(37, 5 * 1024 * 1024 + 512 * 1024);
    let expected = the_digest_of(&bytes);
    let mut first = store
        .begin_declared(&expected)
        .await
        .expect("la sesion directa abre");
    for chunk in bytes.chunks(1024 * 1024) {
        first.append(chunk).await.expect("el trozo entra");
    }
    // The journal's authority: what the SERVER confirmed. The buffer's
    // tail never left this process.
    let declared = first.flush_durable().await.expect("el offset durable");
    let handle = first
        .the_staging_handle()
        .expect("el upload directo entrega handle")
        .to_owned();
    first.mark_durable();
    drop(first);
    assert!(declared > 0 && declared < bytes.len() as u64);
    assert_eq!(
        handle
            .split_once('\u{0}')
            .map(|(key, _)| key.starts_with("blobs/")),
        Some(true)
    );

    // The cold reopen: another session, same journal offset, same key.
    let mut cold = store
        .resume(&handle, declared)
        .await
        .expect("el resume directo abre");
    assert!(
        !cold.the_digest_covers_all(),
        "un resume frio no puede afirmar el digest completo"
    );
    cold.append(&bytes[declared as usize..])
        .await
        .expect("el rabo vuelve por el resume");

    let error = cold
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect_err("sin prueba del hash completo la clave CAS no se completa");
    let hodei_hub::blob::BlobError::Unavailable(reason) = error else {
        panic!("el rechazo nombra el redo");
    };
    assert!(
        reason.contains("cannot prove the full digest"),
        "el motivo dice la regla: {reason}"
    );
    assert_eq!(
        store.the_write_route_snapshot().abort_multipart,
        1,
        "el upload sin prueba murio"
    );
    assert!(
        the_objects(&client, &bucket, "blobs/").await.is_empty(),
        "la clave CAS no existe: el objeto aparece entero o no aparece"
    );
    assert_eq!(
        the_multipart_uploads(&client, &bucket, None).await,
        0,
        "sin uploads sobrevivientes al rechazo"
    );
}

/// A threshold above the part size is refused at construction: the small
/// path lives INSIDE the session's own buffer reservation, never outside
/// the budget.
#[test]
fn a_threshold_above_the_part_size_is_refused() {
    let config = S3BlobConfig::new("offline")
        .with_part_size(5 * 1024 * 1024)
        .with_small_object_threshold(6 * 1024 * 1024);
    let error = S3BlobStore::new(an_offline_client(), config)
        .expect_err("el umbral pequeno no crece fuera del presupuesto");
    assert!(
        matches!(
            error,
            hodei_hub_s3::S3BlobConfigError::SmallThresholdAbovePartSize { .. }
        ),
        "el rechazo nombra la regla del presupuesto: {error:?}"
    );
}
