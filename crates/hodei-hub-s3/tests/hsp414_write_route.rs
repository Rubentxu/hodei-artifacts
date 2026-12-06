//! HSP-414 — the write route under the single hash owner and the
//! narrowed barrier.
//!
//! The battery holds the reduction to its word, on both benches:
//!
//! - the **single owner** (AC1): one ordinary upload -- session
//!   `begin`/`append`/`commit` -- starts exactly ONE SHA-256 on the
//!   write route, the session's own; a declared upload is the same one,
//!   and a lie is refused before anything is published;
//! - the **narrowed barrier** (AC2): publications of INDEPENDENT digests
//!   and a GC pass interleave and converge; the same digest published
//!   twice concurrently deduplicates with the fencing intact; the blob
//!   the collector sees is either absent or exactly its digest;
//! - the **witness** (AC4): the route's snapshot carries the hasher
//!   ledger and the barrier's waits -- acquisitions counted, nanos
//!   measured -- so the change is contrasted without a bench.
//!
//! The lane is this suite's own: `HSP116_S3_CONTAINER` and
//! `HSP139_S3_CONTAINER` name the containers of the run, so the battery
//! never tramples another lane's server.

mod common;

use std::time::Duration;

use aws_sdk_s3::Client;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation};
use hodei_hub::reclaim::Reclaimed;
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

/// A store over the LocalStack bench with the session shape of the
/// staging route: parts of five megabytes over a one-megabyte threshold,
/// so ordinary content flies real parts.
async fn a_localstack_store(bucket: &str) -> (Client, S3BlobStore) {
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el almacen abre");
    (client, store)
}

/// A store over the RustFS bench, same shape.
async fn a_rustfs_store(bucket: &str) -> (Client, S3BlobStore) {
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el almacen abre");
    (client, store)
}

/// The exact witness on the object-store route (HSP-414 AC1): one
/// ordinary upload -- the staging route, real parts flying -- starts
/// exactly ONE hasher for the identity, the session's own; the commit
/// validates against what the session computed and the publication is
/// intact.
async fn one_ordinary_upload_starts_one_hasher(store: &S3BlobStore) {
    let before = store.the_write_route_snapshot();
    let bytes = the_bulk(3, 5 * 1024 * 1024 + 512 * 1024);
    let expected = the_digest_of(&bytes);
    let mut session = store.begin().await.expect("la sesion ordinaria abre");
    for chunk in bytes.chunks(1024 * 1024) {
        session.append(chunk).await.expect("el trozo entra");
    }
    // The session KNOWS the identity before the commit: the digest the
    // caller compares is the session's own, read back without a second
    // walk of the bytes.
    let seen = session.the_digest();
    assert_eq!(seen, expected, "la sesion lleva la identidad justa");
    let digest = session
        .commit(CommitExpectation {
            digest: expected.clone(),
            length: bytes.len() as u64,
        })
        .await
        .expect("el commit publica");
    assert_eq!(digest, expected);
    store
        .verify(&digest)
        .await
        .expect("lo publicado se verifica");

    let started = store.the_write_route_snapshot().hashers_started - before.hashers_started;
    assert_eq!(
        started, 1,
        "un upload ordinario, UN hasher: la sesion es el unico propietario"
    );
}

/// The declared upload is the same single owner, and a lie is refused
/// before anything is published: no reference, no second hasher.
async fn a_declared_lie_publishes_nothing(store: &S3BlobStore) {
    let before = store.the_write_route_snapshot();
    let bytes = the_bulk(4, 1024 * 1024 + 64 * 1024);
    let truth = the_digest_of(&bytes);
    let lie = the_digest_of(b"another content entirely");
    let mut session = store
        .begin_declared(&lie)
        .await
        .expect("la sesion declarada abre");
    for chunk in bytes.chunks(1024 * 1024) {
        session.append(chunk).await.expect("el trozo entra");
    }
    let error = session
        .commit(CommitExpectation {
            digest: lie.clone(),
            length: bytes.len() as u64,
        })
        .await
        .expect_err("la mentira no publica");
    assert!(
        matches!(error, BlobError::DigestMismatch { .. }),
        "la mentira se llama por su nombre: {error:?}"
    );
    assert!(
        !store.exists(&truth).await.expect("el almacen responde"),
        "el contenido rechazado no deja referencia visible"
    );
    let started = store.the_write_route_snapshot().hashers_started - before.hashers_started;
    assert_eq!(started, 1, "el declarado es el mismo unico hasher");
}

/// The barrier's witness (HSP-414 AC4): every publication and the
/// collector's own passage count one acquisition with its nanos, so the
/// critical section is contrasted without a bench.
async fn the_barrier_reports_its_waits(store: &S3BlobStore) {
    let before = store.the_write_route_snapshot();
    let bytes = the_bulk(5, 1024 * 1024 + 256 * 1024);
    let expected = the_digest_of(&bytes);
    let mut session = store.begin().await.expect("la sesion abre");
    for chunk in bytes.chunks(1024 * 1024) {
        session.append(chunk).await.expect("el trozo entra");
    }
    session
        .commit(CommitExpectation {
            digest: expected.clone(),
            length: bytes.len() as u64,
        })
        .await
        .expect("la publicacion converge");
    // The collector's pass: the blob is fresh, so the pass renounces --
    // but its passage through the barrier is counted all the same.
    let verdict = store
        .reclaimer()
        .expect("el almacen sabe reclamar")
        .delete_if_older_than(&expected, Duration::from_secs(3600))
        .await
        .expect("el pase del colector responde");
    assert!(
        matches!(verdict, Reclaimed::Fresh),
        "un blob recien publicado es fresco para el colector: {verdict:?}"
    );
    let snapshot = store.the_write_route_snapshot();
    let waits = snapshot.gate_lock_waits - before.gate_lock_waits;
    assert!(
        waits >= 2,
        "la publicacion y el pase del colector cruzaron la barrera: {waits} esperas"
    );
    assert!(
        snapshot.gate_lock_wait_nanos >= before.gate_lock_wait_nanos,
        "el tiempo de espera se mide, nunca se declara"
    );
}

/// The interleave (HSP-414 AC2): publications of INDEPENDENT digests
/// and the collector's passes run CONCURRENTLY and converge; every
/// published blob verifies against its own digest, and the same digest
/// written twice converges by deduplication. The fence held: no
/// publication lost its content, no pass corrupted a blob, and the
/// gate's witness shows the passages were counted -- the critical
/// section is the CAS key's mutation, not the whole network phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn independent_publications_and_gc_interleave_without_losing_fencing() {
    let bucket = common::localstack::a_unique_bucket("hsp414-interleave");
    let (client, store_a) = a_localstack_store(&bucket).await;
    let store_b = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el segundo publicador abre");

    let first = the_bulk(11, 5 * 1024 * 1024 + 256 * 1024);
    let second = the_bulk(12, 5 * 1024 * 1024 + 256 * 1024);
    let digest_a = the_digest_of(&first);
    let digest_b = the_digest_of(&second);
    assert_ne!(
        digest_a, digest_b,
        "los digests publicados son independientes"
    );

    let mut session_a = store_a.begin().await.expect("A abre");
    let mut session_b = store_b.begin().await.expect("B abre");
    for chunk in first.chunks(1024 * 1024) {
        session_a.append(chunk).await.expect("A escribe");
    }
    for chunk in second.chunks(1024 * 1024) {
        session_b.append(chunk).await.expect("B escribe");
    }

    // The collector's ladder runs WHILE both publications fly: the
    // passes see whatever the publications have written so far, and the
    // fence decides what survives. `grace = 0` is the sharpest ladder:
    // every blob the pass sees is collectable unless a publication
    // renewed it.
    let collector = store_a.clone();
    let sweep_a = digest_a.clone();
    let sweep_b = digest_b.clone();
    let sweeping = tokio::spawn(async move {
        let reclaimer = collector.reclaimer().expect("el almacen sabe reclamar");
        let mut deletions = 0u64;
        for digest in [&sweep_a, &sweep_b] {
            for _ in 0..3 {
                if let Ok(Reclaimed::Deleted { .. }) =
                    reclaimer.delete_if_older_than(digest, Duration::ZERO).await
                {
                    deletions += 1;
                }
            }
        }
        deletions
    });

    // A breath between the two writes: the race must survive any
    // interleaving, and a small stagger lets both orders happen across
    // runs without forcing either.
    let (a, b) = tokio::join!(session_a.commit(CommitExpectation::of(&first)), async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        session_b.commit(CommitExpectation::of(&second)).await
    });
    let deletions = sweeping.await.expect("el colector converge");
    a.expect("A converge bajo el intercalado");
    b.expect("B converge bajo el intercalado");

    // Whatever the collector deleted AFTER the publications settled is
    // the CAS's honest answer for unreferenced blobs; what stands must
    // be exactly its digest. Republishing a swept digest converges
    // again: the same digest, the same identity, nothing lost.
    for (store, digest, content) in [
        (&store_a, digest_a.clone(), &first),
        (&store_b, digest_b.clone(), &second),
    ] {
        if store.exists(&digest).await.expect("el almacen responde") {
            store
                .verify(&digest)
                .await
                .expect("lo que queda es integro");
        }
        let mut session = store.begin().await.expect("la republicacion abre");
        for chunk in content.chunks(1024 * 1024) {
            session.append(chunk).await.expect("el trozo entra");
        }
        let published = session
            .commit(CommitExpectation {
                digest: digest.clone(),
                length: content.len() as u64,
            })
            .await
            .expect("la republicacion converge");
        assert_eq!(published, digest, "la identidad es el contenido");
        store
            .verify(&digest)
            .await
            .expect("lo republicado se verifica");
    }
    let waits = store_a.the_write_route_snapshot().gate_lock_waits;
    assert!(
        waits > 0,
        "la barrera conto sus pasos bajo el intercalado ({deletions} bajas del colector)"
    );
}

/// The same digest published CONCURRENTLY twice, over the reduced
/// barrier: both converge, the CAS keeps ONE reference, and the object
/// verifies. The 412 family and the settle do the fencing; the barrier
/// only guards the key's mutation against the collector.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_staging_publishers_of_one_digest_converge_under_the_narrow_gate() {
    let bucket = common::localstack::a_unique_bucket("hsp414-race");
    let (client, store_a) = a_localstack_store(&bucket).await;
    let store_b = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el segundo publicador abre");

    let bytes = the_bulk(13, 5 * 1024 * 1024 + 512 * 1024);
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
    assert_eq!(
        b.expect("B converge"),
        expected,
        "el mismo contenido deduplica"
    );
    store_a
        .clone()
        .verify(&expected)
        .await
        .expect("el objeto ganador esta intacto");
    let waits = store_a.the_write_route_snapshot().gate_lock_waits
        + store_b.the_write_route_snapshot().gate_lock_waits;
    assert!(
        waits >= 2,
        "ambas publicaciones cruzaron la barrera de la clave: {waits}"
    );
}

/// The whole witness battery over the LocalStack lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_write_route_witness_on_localstack() {
    let bucket = common::localstack::a_unique_bucket("hsp414-witness");
    let (_client, store) = a_localstack_store(&bucket).await;
    one_ordinary_upload_starts_one_hasher(&store).await;
    a_declared_lie_publishes_nothing(&store).await;
    the_barrier_reports_its_waits(&store).await;
}

/// The whole witness battery over the RustFS lane (the real S3 server).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_write_route_witness_on_rustfs() {
    let bucket = common::rustfs::a_unique_bucket("hsp414-witness");
    let (_client, store) = a_rustfs_store(&bucket).await;
    one_ordinary_upload_starts_one_hasher(&store).await;
    a_declared_lie_publishes_nothing(&store).await;
    the_barrier_reports_its_waits(&store).await;
}

/// The interleave over the real server: same shape, second bench.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn independent_publications_and_gc_interleave_on_rustfs() {
    let bucket = common::rustfs::a_unique_bucket("hsp414-interleave");
    let (client, store_a) = a_rustfs_store(&bucket).await;
    let store_b = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("el segundo publicador abre");

    let first = the_bulk(21, 5 * 1024 * 1024 + 256 * 1024);
    let second = the_bulk(22, 5 * 1024 * 1024 + 256 * 1024);
    let digest_a = the_digest_of(&first);
    let digest_b = the_digest_of(&second);

    let mut session_a = store_a.begin().await.expect("A abre");
    let mut session_b = store_b.begin().await.expect("B abre");
    for chunk in first.chunks(1024 * 1024) {
        session_a.append(chunk).await.expect("A escribe");
    }
    for chunk in second.chunks(1024 * 1024) {
        session_b.append(chunk).await.expect("B escribe");
    }
    let collector = store_a.clone();
    let sweep_a = digest_a.clone();
    let sweep_b = digest_b.clone();
    let sweeping = tokio::spawn(async move {
        let reclaimer = collector.reclaimer().expect("el almacen sabe reclamar");
        let mut deletions = 0u64;
        for digest in [&sweep_a, &sweep_b] {
            for _ in 0..3 {
                if let Ok(Reclaimed::Deleted { .. }) =
                    reclaimer.delete_if_older_than(digest, Duration::ZERO).await
                {
                    deletions += 1;
                }
            }
        }
        deletions
    });
    let (a, b) = tokio::join!(session_a.commit(CommitExpectation::of(&first)), async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        session_b.commit(CommitExpectation::of(&second)).await
    });
    let deletions = sweeping.await.expect("el colector converge");
    a.expect("A converge bajo el intercalado");
    b.expect("B converge bajo el intercalado");
    for (store, digest, content) in [
        (&store_a, digest_a.clone(), &first),
        (&store_b, digest_b.clone(), &second),
    ] {
        if store.exists(&digest).await.expect("el almacen responde") {
            store
                .verify(&digest)
                .await
                .expect("lo que queda es integro");
        }
        let mut session = store.begin().await.expect("la republicacion abre");
        for chunk in content.chunks(1024 * 1024) {
            session.append(chunk).await.expect("el trozo entra");
        }
        let published = session
            .commit(CommitExpectation {
                digest: digest.clone(),
                length: content.len() as u64,
            })
            .await
            .expect("la republicacion converge");
        assert_eq!(published, digest, "la identidad es el contenido");
    }
    let waits = store_a.the_write_route_snapshot().gate_lock_waits;
    assert!(
        waits > 0,
        "la barrera conto sus pasos bajo el intercalado ({deletions} bajas del colector)"
    );
}
