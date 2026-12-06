//! The common contract of the BlobStore backends.
//!
//! The suite is defined once here; each backend runs it in its
//! own test file. What is asserted of one is asserted of the other:
//! put/get/stat, digest, double publication, error, cancellation,
//! streaming and ranges.

// The test binaries share this module: each one uses a part.
#![allow(dead_code)]

pub mod conditional_double;
pub mod conformity;
pub mod localstack;
pub mod rustfs;

use hodei_evidence::{ContentDigest, DigestAlgorithm};
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, CommitExpectation, ReadPolicy, ReadRange, ReadRequest,
};

/// The suite's content: distinguishable bytes.
pub fn the_bytes() -> Vec<u8> {
    (0u8..=255).cycle().take(5000).collect()
}

/// put and get: what comes out by the digest is exactly what went in.
async fn case_put_and_get_roundtrip(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    assert_eq!(digest, ContentDigest::of_bytes(&bytes));
    let read_back = store.get(&digest).await.expect("el contenido se lee");
    assert_eq!(read_back, bytes, "lo que sale es lo que entro");
}

/// stat: existing and measuring lengths without reading the content.
async fn case_stat(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    assert!(
        store
            .exists(&digest)
            .await
            .expect("existe se puede preguntar")
    );
    assert_eq!(
        store.length(&digest).await.expect("la longitud sin leer"),
        bytes.len() as u64
    );
    let absent = ContentDigest::of_bytes(b"never stored");
    assert!(
        !store
            .exists(&absent)
            .await
            .expect("no existe tambien se puede preguntar")
    );
    assert_eq!(
        store.length(&absent).await.unwrap_err(),
        BlobError::NotFound
    );
}

/// The digest rules: asking for a digest that does not exist is a failure,
/// never someone else's content.
async fn case_digest_is_the_identity(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let read = store
        .get_with(&digest, ReadPolicy::Trust)
        .await
        .expect("confiar es leer sin recalcular");
    assert_eq!(read, bytes);
    store
        .verify(&digest)
        .await
        .expect("verificar lo bueno pasa");

    let absent = ContentDigest::of_bytes(b"absent content");
    assert_eq!(store.get(&absent).await.unwrap_err(), BlobError::NotFound);
    assert_eq!(
        store.verify(&absent).await.unwrap_err(),
        BlobError::NotFound
    );
}

/// Double publication: the same content twice is not an error and is not
/// stored twice.
async fn case_double_publishing(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let first = store.put(&bytes).await.expect("la primera publicacion");
    let second = store.put(&bytes).await.expect("la segunda no es error");
    assert_eq!(first, second, "la identidad es el contenido");
    let read_back = store.get(&first).await.expect("el contenido se lee");
    assert_eq!(read_back, bytes, "y sigue siendo el mismo");
}

/// The commit validates: what is declared rules, and what does not match is not published.
async fn case_commit_validates(store: &dyn BlobStore) {
    // Content specific to this case: the previous ones already published
    // `the_bytes()`, and asking about theirs would say nothing about the commit.
    let bytes = b"content that only this case tries to commit".to_vec();
    let lie = CommitExpectation {
        digest: ContentDigest::of_bytes(b"another content entirely"),
        length: bytes.len() as u64,
    };
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("los bytes entran");
    let error = session
        .commit(lie)
        .await
        .expect_err("un digest mentiroso no publica");
    assert!(
        matches!(error, BlobError::DigestMismatch { .. }),
        "la mentira del digest se llama por su nombre: {error}"
    );

    let lie_length = CommitExpectation {
        digest: ContentDigest::of_bytes(&bytes),
        length: bytes.len() as u64 + 1,
    };
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("los bytes entran");
    let error = session
        .commit(lie_length)
        .await
        .expect_err("una longitud mentirosa no publica");
    assert!(
        matches!(error, BlobError::LengthMismatch { .. }),
        "la mentira de longitud se llama por su nombre: {error}"
    );

    let lie_algorithm = CommitExpectation {
        digest: ContentDigest {
            algorithm: DigestAlgorithm::Sha512,
            value: "ab".repeat(64),
        },
        length: bytes.len() as u64,
    };
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("los bytes entran");
    let error = session
        .commit(lie_algorithm)
        .await
        .expect_err("un algoritmo que este almacen no calcula no publica");
    assert!(
        matches!(error, BlobError::UnsupportedAlgorithm(_)),
        "el algoritmo ajeno se llama por su nombre: {error}"
    );

    // And none of the three denials left a visible reference.
    let uncommitted = ContentDigest::of_bytes(&bytes);
    assert!(
        !store
            .exists(&uncommitted)
            .await
            .expect("preguntar se puede"),
        "lo rechazado no existe: no quedo ninguna referencia visible"
    );
}

/// Cancellation: aborting a session publishes nothing, and the dead session
/// admits no more operations.
async fn case_cancellation(store: &dyn BlobStore) {
    // Own content: other cases already published `the_bytes()`, and
    // asking about theirs would say nothing about the cancellation.
    let bytes = b"content this case only appends, and then aborts".to_vec();
    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&bytes).await.expect("los bytes entran");
    session.abort().await.expect("abortar es limpio");
    let error = session.append(b"more").await.unwrap_err();
    assert_eq!(error, BlobError::SessionClosed, "muerta, no escribe");
    session
        .abort()
        .await
        .expect("abortar dos veces no es error");
    assert!(
        !store
            .exists(&ContentDigest::of_bytes(&bytes))
            .await
            .expect("preguntar se puede"),
        "lo abortado no existe"
    );
}

/// Streaming: the content enters in chunks and comes out verified by its
/// digest, which the session knows before the commit.
async fn case_streaming_session(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let mut session = store.begin().await.expect("la sesion abre");
    let mut sent = 0usize;
    while sent < bytes.len() {
        let end = (sent + 700).min(bytes.len());
        session
            .append(&bytes[sent..end])
            .await
            .expect("el trozo entra");
        sent = end;
    }
    assert_eq!(session.bytes_written(), bytes.len() as u64);
    let digest = session.the_digest();
    assert_eq!(
        digest,
        ContentDigest::of_bytes(&bytes),
        "la sesion lleva la cuenta justa"
    );
    let committed = session
        .commit(CommitExpectation::of(&bytes))
        .await
        .expect("el commit cuadra y publica");
    assert_eq!(committed, digest);
    assert_eq!(store.get(&committed).await.expect("y se puede leer"), bytes);
}

/// Ranges: reading a part without fetching the whole, and the range that does not exist is
/// reported with what there is.
async fn case_range_reads(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let range = store
        .read_range(&digest, 10, 5)
        .await
        .expect("el tramo se sirve");
    assert_eq!(range, bytes[10..15]);
    let error = store.read_range(&digest, 4995, 10).await.unwrap_err();
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 10,
            found: 5
        },
        "el tramo que asoma del final no se sirve truncado"
    );
    let error = store.read_range(&digest, 10_000, 1).await.unwrap_err();
    assert!(
        matches!(
            error,
            BlobError::LengthMismatch { .. } | BlobError::NotFound
        ),
        "el offset pasado del final tampoco es un tramo: {error}"
    );
}

/// Zero bytes: empty content also has a digest and also travels.
async fn case_empty_content(store: &dyn BlobStore) {
    let digest = store.put(&[]).await.expect("lo vacio se guarda");
    assert_eq!(digest, ContentDigest::of_bytes(&[]));
    assert_eq!(store.get(&digest).await.expect("lo vacio se lee").len(), 0);
    assert_eq!(store.length(&digest).await.expect("lo vacio mide cero"), 0);
}

/// The error of an open that must not open. It is `unwrap_err` without
/// asking the session handle to be printable: what matters is the named
/// error, not the bytes it did not serve.
async fn the_open_error(
    open: impl std::future::Future<Output = Result<Box<dyn BlobReadSession>, BlobError>>,
) -> BlobError {
    match open.await {
        Err(error) => error,
        Ok(_) => panic!("la sesion no debia abrir: el fallo se llama por su nombre"),
    }
}

/// A read session opened whole: what it fixed at open is the truth of the
/// source, and the bytes come out in order until the session says `None`.
async fn case_read_session_serves_the_whole_content(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("la sesion de lectura abre");

    let info = session.the_info().clone();
    assert_eq!(info.digest, digest, "la sesion sirve el digest pedido");
    assert_eq!(info.total_length, bytes.len() as u64, "la longitud total");
    assert_eq!(info.offset, 0, "la sesion entera empieza en el origen");
    assert_eq!(info.length, bytes.len() as u64, "y sirve todo el contenido");

    let mut drained: Vec<u8> = Vec::with_capacity(bytes.len());
    while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
        drained.extend_from_slice(&chunk);
    }
    assert_eq!(drained, bytes, "lo que sale en orden es lo que entro");
    assert_eq!(session.bytes_read(), bytes.len() as u64, "la cuenta justa");
    assert!(
        session
            .next_chunk()
            .await
            .expect("agotada dice que no hay")
            .is_none(),
        "agotada sigue diciendo que no hay: None es idempotente"
    );
}

/// A read session opened by interval: only the interval's bytes, in order,
/// and nothing of the rest.
async fn case_read_session_serves_exactly_the_interval(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let mut session = store
        .open_read(
            &digest,
            ReadRequest {
                range: Some(ReadRange {
                    offset: 10,
                    length: 5,
                }),
                ..ReadRequest::default()
            },
        )
        .await
        .expect("la sesion de rango abre");

    let info = session.the_info().clone();
    assert_eq!(
        info.total_length,
        bytes.len() as u64,
        "la total no es la del tramo"
    );
    assert_eq!((info.offset, info.length), (10, 5), "el tramo fijado");

    let mut drained: Vec<u8> = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
        drained.extend_from_slice(&chunk);
    }
    assert_eq!(drained, bytes[10..15], "solo el tramo pedido");
    assert_eq!(session.bytes_read(), 5);
}

/// A closed session says so: after `close` no more bytes are served, and
/// closing again is not an error.
async fn case_read_session_close_is_explicit(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("la sesion abre");
    let _ = session.next_chunk().await.expect("un trozo sale");
    session.close().await.expect("cerrar es limpio");
    let error = session.next_chunk().await.unwrap_err();
    assert_eq!(error, BlobError::SessionClosed, "cerrada, no sirve");
    session.close().await.expect("cerrar dos veces no es error");
}

/// The range that does not exist fails closed, named, before any byte:
/// the same verdict the compatibility `read_range` gives.
async fn case_read_session_rejects_a_range_that_does_not_exist(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");

    // A range that goes past the end is not a short range: it is refused,
    // saying how much there was.
    let error = the_open_error(store.open_read(
        &digest,
        ReadRequest {
            range: Some(ReadRange {
                offset: 4995,
                length: 10,
            }),
            ..ReadRequest::default()
        },
    ))
    .await;
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 10,
            found: 5
        },
        "el tramo que asoma del final no se abre truncado"
    );

    // An offset past the end has nothing to serve.
    let error = the_open_error(store.open_read(
        &digest,
        ReadRequest {
            range: Some(ReadRange {
                offset: 10_000,
                length: 1,
            }),
            ..ReadRequest::default()
        },
    ))
    .await;
    assert!(
        matches!(error, BlobError::LengthMismatch { .. }),
        "el offset pasado del final tampoco abre sesion: {error}"
    );

    // Nothing was emitted: the session never came back.
    // (The error was raised at open, before the first byte.)
}

/// The expected length is a claim the source must confirm: a lie fails
/// closed at open, before the first byte is emitted.
async fn case_read_session_rejects_a_lying_expected_length(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let error = the_open_error(store.open_read(
        &digest,
        ReadRequest {
            expected_length: Some(bytes.len() as u64 + 1),
            ..ReadRequest::default()
        },
    ))
    .await;
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: bytes.len() as u64 + 1,
            found: bytes.len() as u64
        },
        "la longitud mentirosa se llama por su nombre y no emite bytes"
    );

    // And the same lie about the total, told through a range request.
    let error = the_open_error(store.open_read(
        &digest,
        ReadRequest {
            range: Some(ReadRange {
                offset: 0,
                length: 5,
            }),
            expected_length: Some(1),
        },
    ))
    .await;
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 1,
            found: bytes.len() as u64
        },
        "la mentira sobre el total se descubre aunque el tramo sea pequeno"
    );
}

/// A true expected length opens: the claim and the source agree.
async fn case_read_session_accepts_a_true_expected_length(store: &dyn BlobStore) {
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let mut session = store
        .open_read(
            &digest,
            ReadRequest {
                expected_length: Some(bytes.len() as u64),
                ..ReadRequest::default()
            },
        )
        .await
        .expect("la longitud verdadera abre");
    let mut drained: Vec<u8> = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
        drained.extend_from_slice(&chunk);
    }
    assert_eq!(drained, bytes);
}

/// The content that is not there does not open a session: `NotFound`,
/// the same verdict a `get` would give.
async fn case_read_session_of_a_content_that_is_not_there(store: &dyn BlobStore) {
    let absent = ContentDigest::of_bytes(b"never stored for the read session");
    let error = the_open_error(store.open_read(&absent, ReadRequest::default())).await;
    assert_eq!(error, BlobError::NotFound);
}

/// Empty content opens and serves exactly nothing: the session is
/// exhausted before the first ask.
async fn case_read_session_of_empty_content(store: &dyn BlobStore) {
    let digest = store.put(&[]).await.expect("lo vacio se guarda");
    let mut whole = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("el vacio abre");
    assert_eq!(whole.the_info().length, 0);
    assert!(
        whole
            .next_chunk()
            .await
            .expect("el vacio no emite")
            .is_none(),
        "el vacio esta agotado antes de la primera pregunta"
    );
    assert_eq!(whole.bytes_read(), 0);

    // And an empty interval of a content that exists, too.
    let bytes = the_bytes();
    let digest = store.put(&bytes).await.expect("el contenido se guarda");
    let mut empty_interval = store
        .open_read(
            &digest,
            ReadRequest {
                range: Some(ReadRange {
                    offset: 3,
                    length: 0,
                }),
                ..ReadRequest::default()
            },
        )
        .await
        .expect("el tramo vacio abre");
    assert_eq!(
        (
            empty_interval.the_info().offset,
            empty_interval.the_info().length
        ),
        (3, 0)
    );
    assert!(
        empty_interval
            .next_chunk()
            .await
            .expect("el tramo vacio no emite")
            .is_none(),
        "un tramo de cero bytes esta agotado de nacimiento"
    );
}

/// The whole read-session contract, the same for every backend that opens
/// native sessions: memory, file and object store answer the same, and a
/// failure is always closed and named.
pub async fn the_read_session_suite(store: &dyn BlobStore) {
    case_read_session_serves_the_whole_content(store).await;
    case_read_session_serves_exactly_the_interval(store).await;
    case_read_session_close_is_explicit(store).await;
    case_read_session_rejects_a_range_that_does_not_exist(store).await;
    case_read_session_rejects_a_lying_expected_length(store).await;
    case_read_session_accepts_a_true_expected_length(store).await;
    case_read_session_of_a_content_that_is_not_there(store).await;
    case_read_session_of_empty_content(store).await;
}

/// The whole suite, the same for both backends.
pub async fn the_suite(store: &dyn BlobStore) {
    case_put_and_get_roundtrip(store).await;
    case_stat(store).await;
    case_digest_is_the_identity(store).await;
    case_double_publishing(store).await;
    case_commit_validates(store).await;
    case_cancellation(store).await;
    case_streaming_session(store).await;
    case_range_reads(store).await;
    case_empty_content(store).await;
}
