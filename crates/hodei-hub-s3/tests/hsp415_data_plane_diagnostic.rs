//! HSP-415 — the data plane's cost diagnostic (LST-12).
//!
//! The counters the diagnostic aggregates: the write route and its
//! gate (HSP-412/414), the READ route the store spends on gets, heads
//! and ranges -- bytes served and integrity verdicts included
//! (HSP-415 AC#1) --, the range integrity accounting (HSP-417), and
//! the joint budgets (HSP-403). What the base lacked was the
//! aggregation contract: one readable diagnostic whose labels are a
//! CLOSED and BOUNDED vocabulary, and whose advice cites only MEASURED
//! counters -- never a declared capacity dressed up as performance.
//!
//! The battery holds that contract, offline and deterministic:
//!
//! - the **quiet store**: a fresh store's diagnostic is all zeros, its
//!   advice empty, its backend named by the DECLARED profile;
//! - the **accounting focal (AC#1)**: one GET, one HEAD and one Range
//!   over a real store against an in-process wire bench count exactly
//!   1/1/1, and the bytes served square with what was delivered;
//! - the **integrity focal (AC#1)**: a corrupt or lying source is
//!   refused and the refusal is OBSERVABLE in the counters, in the
//!   snapshot and in the rendered report;
//! - the **falsable question**: no advice may cite a declared bound as
//!   evidence; every advice names measured fields only;
//! - the **vocabulary**: labels, advice codes and saturation notes are
//!   closed sets; no digest, URL, account or secret can enter the
//!   diagnosis, and `unknown` is shown as unknown.
//!
//! The zero-occupancy-after-cancellation focal lives in the root
//! crate's target (`hsp415_budget_cancellation`), where the joint
//! budget and its pulse are visible.
//!
//! RED STATE OF THE READ-ROUTE ROUND, NOT THE DELIVERY: the read
//! route's counters (`ReadRouteSnapshot`, `the_read_route_snapshot`)
//! do not exist yet (E0432/E0599); this file fixes the verifiable
//! contract, the implementation lands in the next commit.

mod common;

use common::wire::WireBench;
use hodei_evidence::ContentDigest;
use hodei_hub::RangeIntegritySnapshot;
use hodei_hub::blob::{BlobError, BlobReadSession, BlobStore, ReadRequest};
use hodei_hub_s3::{
    AdviceCode, CapabilityState, OperationLabel, ReadRouteSnapshot, S3BackendProfile, S3BlobConfig,
    S3BlobStore, S3Capabilities, THE_ADVICE_CODES, THE_LABELS, THE_MEASURED_FIELDS,
    WriteRouteDiagnostic, WriteRouteLimits, WriteRouteSnapshot,
};
use sha2::{Digest as _, Sha256};

/// The declared field names: provenance and bounds, NEVER evidence.
const THE_DECLARED_FIELDS: [&str; 6] = [
    "small_object_threshold",
    "part_size",
    "max_inflight_parts",
    "the_memory_per_session",
    "profile",
    "declared_by",
];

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

/// An offline store: a real `S3BlobStore` over a client configured
/// against no endpoint. Nothing connects; the counters, the limits and
/// the declared capabilities are read in process.
fn an_offline_store(profile: S3BackendProfile) -> S3BlobStore {
    let client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build(),
    );
    S3BlobStore::new(
        client,
        S3BlobConfig::new("offline-bucket").with_profile(profile),
    )
    .expect("el almacen abre sin red")
}

/// The write route limits of the offline battery, explicit.
fn the_limits() -> WriteRouteLimits {
    WriteRouteLimits {
        small_object_threshold: 1024 * 1024,
        part_size: 8 * 1024 * 1024,
        max_inflight_parts: 4,
        the_memory_per_session: 32 * 1024 * 1024,
    }
}

/// The count of one operation label in the diagnosis.
fn the_count_of(diagnostic: &WriteRouteDiagnostic, label: OperationLabel) -> u64 {
    diagnostic
        .operations
        .iter()
        .find(|(candidate, _)| *candidate == label)
        .map(|(_, count)| *count)
        .unwrap_or(0)
}

/// A fresh store reports a quiet diagnosis: zeros -- the write route's
/// AND the read route's --, no advice, and the backend named by what
/// the deployment DECLARED.
#[test]
fn a_fresh_store_reports_a_quiet_diagnostic() {
    let store = an_offline_store(S3BackendProfile::Localstack);
    let diagnostic = WriteRouteDiagnostic::of_store(&store, None);

    for label in [
        OperationLabel::PutObject,
        OperationLabel::CreateMultipart,
        OperationLabel::UploadPart,
        OperationLabel::UploadPartCopy,
        OperationLabel::CompleteMultipart,
        OperationLabel::CopyObject,
        OperationLabel::AbortMultipart,
        OperationLabel::Get,
        OperationLabel::Head,
        OperationLabel::RangeGet,
    ] {
        assert_eq!(
            the_count_of(&diagnostic, label),
            0,
            "una tienda recien abierta no ha gastado operaciones"
        );
    }
    assert_eq!(
        diagnostic.hashers_started, 0,
        "sin publicaciones no hay hashers"
    );
    assert_eq!(
        diagnostic.gate.acquisitions, 0,
        "sin publicaciones no hay gate"
    );
    assert_eq!(
        diagnostic.gate.average_wait_nanos, None,
        "sin adquisiciones medidas el promedio es unknown, nunca cero"
    );
    assert_eq!(
        diagnostic.reads,
        hodei_hub_s3::ReadReading::default(),
        "sin lecturas la ruta de lectura esta en calma"
    );
    assert_eq!(
        store.the_read_route_snapshot(),
        ReadRouteSnapshot::default(),
        "los contadores de lectura de una tienda recien abierta son cero"
    );
    assert!(
        diagnostic.the_advice().is_empty(),
        "los contadores en calma no aconsejan nada"
    );
    assert_eq!(
        diagnostic.backend.profile, "localstack",
        "la procedencia del backend es la DECLARADA por el perfil"
    );
    assert!(
        !diagnostic.backend.declared_by.is_empty(),
        "la declaracion dice quien la dijo"
    );
}

/// The diagnosis reads exactly what the counters count -- write route
/// AND read route: every labeled count is the counter's value, the
/// gate's average is the measured division, nothing is inferred.
#[test]
fn the_diagnosis_reads_exactly_what_the_counters_count() {
    let snapshot = WriteRouteSnapshot {
        put_object: 3,
        create_multipart: 1,
        upload_part: 7,
        upload_part_copy: 0,
        complete_multipart: 1,
        copy_object: 1,
        abort_multipart: 1,
        hashers_started: 2,
        gate_lock_waits: 4,
        gate_lock_wait_nanos: 200,
    };
    let reads = ReadRouteSnapshot {
        gets: 1,
        range_gets: 2,
        heads: 3,
        bytes_served: 100,
        integrity_failures: 0,
    };
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Rustfs);
    let diagnostic = WriteRouteDiagnostic::of(snapshot, reads, the_limits(), &capabilities, None);

    assert_eq!(the_count_of(&diagnostic, OperationLabel::PutObject), 3);
    assert_eq!(
        the_count_of(&diagnostic, OperationLabel::CreateMultipart),
        1
    );
    assert_eq!(the_count_of(&diagnostic, OperationLabel::UploadPart), 7);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::UploadPartCopy), 0);
    assert_eq!(
        the_count_of(&diagnostic, OperationLabel::CompleteMultipart),
        1
    );
    assert_eq!(the_count_of(&diagnostic, OperationLabel::CopyObject), 1);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::AbortMultipart), 1);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::Get), 1);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::Head), 3);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::RangeGet), 2);
    assert_eq!(
        diagnostic.the_total_operations(),
        20,
        "el total suma TODAS las etiquetas: 14 de escritura y 6 de lectura"
    );
    assert_eq!(diagnostic.hashers_started, 2);
    assert_eq!(diagnostic.gate.acquisitions, 4);
    assert_eq!(diagnostic.gate.total_wait_nanos, 200);
    assert_eq!(
        diagnostic.gate.average_wait_nanos,
        Some(50),
        "el promedio es la division de lo medido, no una estimacion"
    );
    assert_eq!(diagnostic.reads.gets, 1);
    assert_eq!(diagnostic.reads.range_gets, 2);
    assert_eq!(diagnostic.reads.heads, 3);
    assert_eq!(diagnostic.reads.bytes_served, 100);
    assert_eq!(diagnostic.reads.integrity_failures, 0);
}

/// AC#1, the accounting focal: one GET, one HEAD and one Range over a
/// real store against the wire bench count exactly 1/1/1, and the
/// bytes served square with what was delivered.
#[tokio::test]
async fn one_get_one_head_one_range_count_and_the_bytes_square() {
    let content = the_bulk(7, 3072);
    let digest = the_digest_of(&content);
    let bench = WireBench::serving(content.clone()).await;
    let store = S3BlobStore::new(
        bench.the_client().await,
        S3BlobConfig::new("wire-bucket").with_profile(S3BackendProfile::Aws),
    )
    .expect("el almacen abre contra el banco de wire");
    assert_eq!(
        store.the_read_route_snapshot(),
        ReadRouteSnapshot::default(),
        "una tienda recien abierta no ha gastado lecturas"
    );

    let got = store
        .get(&digest)
        .await
        .expect("el contenido entero se sirve");
    assert_eq!(got, content, "lo que sale es lo que entro");
    let existed = store
        .exists(&digest)
        .await
        .expect("la existencia se asienta");
    assert!(existed);
    let mut session = store
        .open_read(&digest, ReadRequest::the_range(1, 2))
        .await
        .expect("la sesion de rango abre");
    let mut served = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("el trozo se sirve") {
        served.extend_from_slice(&chunk);
    }
    assert_eq!(served, content[1..3], "el intervalo pedido es el servido");

    let after = store.the_read_route_snapshot();
    assert_eq!(after.gets, 1, "un GET entero: exactamente un get");
    assert_eq!(after.heads, 1, "una existencia: exactamente un head");
    assert_eq!(
        after.range_gets, 1,
        "un intervalo: exactamente un range_get"
    );
    assert_eq!(
        after.bytes_served,
        (content.len() + 2) as u64,
        "los bytes utiles servidos cuadran con lo entregado"
    );
    assert_eq!(after.integrity_failures, 0, "nada mintio aqui");

    let diagnostic = WriteRouteDiagnostic::of_store(&store, None);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::Get), 1);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::Head), 1);
    assert_eq!(the_count_of(&diagnostic, OperationLabel::RangeGet), 1);
    assert_eq!(diagnostic.reads.bytes_served, (content.len() + 2) as u64);
    let rendered = diagnostic.to_string();
    assert!(
        rendered.contains("get=1")
            && rendered.contains("head=1")
            && rendered.contains("range_get=1"),
        "las lecturas se renderizan con sus etiquetas: {rendered}"
    );
}

/// AC#1, the integrity focal: a corrupt source is refused (the digest
/// does not match) and a lying length is refused (the expected length
/// does not match), and both refusals are OBSERVABLE -- in the
/// counter, in the snapshot, in the rendered report, and in the advice
/// the measured counter names.
#[tokio::test]
async fn a_corrupt_or_lying_source_is_refused_and_observable() {
    let content = the_bulk(9, 512);
    let digest = the_digest_of(&content);
    let lies = the_bulk(11, 512);
    let bench = WireBench::serving(lies).await;
    let store = S3BlobStore::new(
        bench.the_client().await,
        S3BlobConfig::new("wire-bucket").with_profile(S3BackendProfile::Aws),
    )
    .expect("el almacen abre contra el banco de wire");

    let error = store.get(&digest).await.expect_err("la mentira no pasa");
    assert!(
        matches!(error, BlobError::Corrupted { .. }),
        "el veredicto es Corrupted: {error}"
    );
    let snapshot = store.the_read_route_snapshot();
    assert_eq!(
        snapshot.integrity_failures, 1,
        "el fallo de integridad es observable en el contador"
    );
    assert_eq!(snapshot.gets, 1, "el intento se gasto aunque se rechazo");

    let diagnostic = WriteRouteDiagnostic::of_store(&store, None);
    assert_eq!(diagnostic.reads.integrity_failures, 1);
    let rendered = diagnostic.to_string();
    assert!(
        rendered.contains("integrity_failures=1"),
        "el fallo se ve en el informe: {rendered}"
    );
    assert!(
        diagnostic
            .the_advice()
            .iter()
            .any(|advice| advice.code == AdviceCode::IntegrityFailuresObserved),
        "el fallo medido aconseja"
    );

    // The length lie: the verdict comes from the headers, before any
    // byte, and it is the same observable refusal.
    let second = WireBench::serving(the_bulk(11, 512)).await;
    let store = S3BlobStore::new(
        second.the_client().await,
        S3BlobConfig::new("wire-bucket").with_profile(S3BackendProfile::Aws),
    )
    .expect("el almacen abre contra el banco de wire");
    let opened = store
        .open_read(
            &digest,
            ReadRequest {
                range: None,
                expected_length: Some(999),
            },
        )
        .await;
    assert!(
        matches!(opened, Err(BlobError::LengthMismatch { expected: 999, .. })),
        "la longitud mentida se rechaza en la apertura"
    );
    let snapshot = store.the_read_route_snapshot();
    assert_eq!(
        snapshot.integrity_failures, 1,
        "la mentira de longitud cuenta"
    );
    assert_eq!(snapshot.gets, 1, "el intento se gasto aunque se rechazo");
    assert_eq!(snapshot.bytes_served, 0, "a nadie se le sirvio la mentira");
}

/// An observable integrity failure advises FROM THE MEASURED COUNTER:
/// a quiet read route advises nothing about integrity.
#[test]
fn an_observable_integrity_failure_advises_from_the_measured_counter() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let measured = ReadRouteSnapshot {
        gets: 4,
        integrity_failures: 2,
        ..ReadRouteSnapshot::default()
    };
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        measured,
        the_limits(),
        &capabilities,
        None,
    );
    let advice = diagnostic
        .the_advice()
        .into_iter()
        .find(|advice| advice.code == AdviceCode::IntegrityFailuresObserved)
        .expect("el fallo medido se avista");
    assert_eq!(advice.evidence, &["integrity_failures"]);
    for word in [
        "faster",
        "slower",
        "throughput",
        "MB/s",
        "ops/s",
        "performance",
    ] {
        assert!(
            !advice.text.contains(word),
            "el consejo no certifica rendimiento: los contadores son hechos"
        );
    }

    let quiet = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    assert!(
        !quiet
            .the_advice()
            .iter()
            .any(|advice| advice.code == AdviceCode::IntegrityFailuresObserved),
        "una ruta de lectura en calma no aconseja integridad"
    );
}

/// The falsable question, closed by test: every advice cites measured
/// fields only; a declared bound never masquerades as evidence, and a
/// quiet set of counters advises nothing.
#[test]
fn the_advice_names_only_measured_evidence() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let write_cases = vec![
        WriteRouteSnapshot::default(),
        WriteRouteSnapshot {
            gate_lock_waits: 9,
            gate_lock_wait_nanos: 512,
            ..WriteRouteSnapshot::default()
        },
        WriteRouteSnapshot {
            copy_object: 2,
            upload_part_copy: 1,
            ..WriteRouteSnapshot::default()
        },
        WriteRouteSnapshot {
            abort_multipart: 3,
            ..WriteRouteSnapshot::default()
        },
        WriteRouteSnapshot {
            put_object: u64::MAX,
            hashers_started: u64::MAX,
            gate_lock_waits: 1,
            gate_lock_wait_nanos: 1,
            ..WriteRouteSnapshot::default()
        },
    ];
    let read_cases = vec![
        ReadRouteSnapshot::default(),
        ReadRouteSnapshot {
            gets: 9,
            range_gets: 1,
            heads: 2,
            bytes_served: 4096,
            integrity_failures: 1,
        },
        ReadRouteSnapshot {
            gets: u64::MAX,
            range_gets: u64::MAX,
            heads: u64::MAX,
            bytes_served: u64::MAX,
            integrity_failures: u64::MAX,
        },
    ];
    for write_snapshot in write_cases {
        for read_snapshot in &read_cases {
            let diagnostic = WriteRouteDiagnostic::of(
                write_snapshot,
                *read_snapshot,
                the_limits(),
                &capabilities,
                None,
            );
            for advice in diagnostic.the_advice() {
                assert!(
                    !advice.evidence.is_empty(),
                    "un consejo sin evidencia medida no existe"
                );
                for field in advice.evidence {
                    assert!(
                        THE_MEASURED_FIELDS.contains(field),
                        "el consejo {:?} cita `{}`, que no es un contador medido",
                        advice.code,
                        field
                    );
                }
                for declared in THE_DECLARED_FIELDS {
                    assert!(
                        !advice.evidence.contains(&declared),
                        "un consejo cita el limite declarado `{declared}` como si fuera rendimiento real"
                    );
                }
            }
        }
    }
}

/// The label vocabulary is closed and bounded: every variant of every
/// enum is in the declared list, the list has no duplicates, and the
/// backend provenance speaks only the capability vocabulary.
#[test]
fn the_label_vocabulary_is_closed_and_bounded() {
    let labels = [
        OperationLabel::PutObject,
        OperationLabel::CreateMultipart,
        OperationLabel::UploadPart,
        OperationLabel::UploadPartCopy,
        OperationLabel::CompleteMultipart,
        OperationLabel::CopyObject,
        OperationLabel::AbortMultipart,
        OperationLabel::Get,
        OperationLabel::Head,
        OperationLabel::RangeGet,
        OperationLabel::ManifestRange,
        OperationLabel::StrictFallback,
    ];
    assert_eq!(
        labels.len(),
        THE_LABELS.len(),
        "el vocabulario esta cerrado"
    );
    for label in labels {
        assert!(
            THE_LABELS.contains(&label.as_str()),
            "la etiqueta `{}` no esta en el vocabulario declarado",
            label.as_str()
        );
    }
    let mut seen = THE_LABELS.to_vec();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen.len(),
        THE_LABELS.len(),
        "el vocabulario no repite etiquetas"
    );

    let codes = [
        AdviceCode::GateWaited,
        AdviceCode::WritesCopied,
        AdviceCode::RoutesAborted,
        AdviceCode::StrictFallbackMajority,
        AdviceCode::IntegrityFailuresObserved,
    ];
    assert_eq!(
        codes.len(),
        THE_ADVICE_CODES.len(),
        "los consejos estan cerrados"
    );
    for code in codes {
        assert!(
            THE_ADVICE_CODES.contains(&code.as_str()),
            "el consejo `{}` no esta en el vocabulario declarado",
            code.as_str()
        );
    }

    // The measured fields cover the read route (HSP-415 AC#1): the
    // reads the route spends, the bytes it serves, and the integrity
    // verdicts it raises are all MEASURED facts.
    for field in [
        "gets",
        "range_gets",
        "heads",
        "bytes_served",
        "integrity_failures",
    ] {
        assert!(
            THE_MEASURED_FIELDS.contains(&field),
            "el campo de lectura `{field}` es un contador medido declarado"
        );
    }

    // The backend provenance is the DECLARED matrix, only the words the
    // capabilities vocabulary already declares, and only the operations
    // nothing accredits (unknown included: unknown is not a pass).
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Localstack);
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    let expected: Vec<(&str, &str)> = capabilities
        .the_limits()
        .into_iter()
        .filter(|(_, state)| !state.accredits())
        .map(|(operation, state)| (operation.as_str(), state.as_str()))
        .collect();
    assert_eq!(
        diagnostic.backend.not_accredited, expected,
        "la procedencia lista exactamente lo que la declaracion no acredita"
    );
    for (_, state) in &diagnostic.backend.not_accredited {
        assert_ne!(
            *state,
            CapabilityState::Documented.as_str(),
            "lo documentado se acredita y no se lista"
        );
        assert_ne!(
            *state,
            CapabilityState::Observed.as_str(),
            "lo observado se acredita y no se lista"
        );
    }
}

/// No high-cardinality value can enter the diagnosis: whatever the
/// counters carry, the diagnosis renders labels and numbers only -- no
/// digest-shaped run, no URL, no account, no secret.
#[test]
fn no_high_cardinality_value_can_enter_the_diagnosis() {
    let adversarial = WriteRouteSnapshot {
        put_object: u64::MAX,
        create_multipart: u64::MAX,
        upload_part: u64::MAX,
        upload_part_copy: u64::MAX,
        complete_multipart: u64::MAX,
        copy_object: u64::MAX,
        abort_multipart: u64::MAX,
        hashers_started: u64::MAX,
        gate_lock_waits: u64::MAX,
        gate_lock_wait_nanos: u64::MAX,
    };
    let adversarial_reads = ReadRouteSnapshot {
        gets: u64::MAX,
        range_gets: u64::MAX,
        heads: u64::MAX,
        bytes_served: u64::MAX,
        integrity_failures: u64::MAX,
    };
    let range = RangeIntegritySnapshot {
        manifest_ranges_served: u64::MAX,
        strict_fallbacks: u64::MAX,
        blocks_read: u64::MAX,
        source_bytes_read: u64::MAX,
        bytes_served: u64::MAX,
    };
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Unknown);
    let diagnostic = WriteRouteDiagnostic::of(
        adversarial,
        adversarial_reads,
        the_limits(),
        &capabilities,
        Some(range),
    );
    let rendered = diagnostic.to_string();

    for token in ["http", "s3://", "arn:", "@", "\\"] {
        assert!(
            !rendered.contains(token),
            "el diagnostico no lleva `{token}` en el texto: la etiqueta es de vocabulario, no de contenido"
        );
    }
    // No digest-shaped run: 64 hexadecimal characters in a row is the
    // shape of a SHA-256, and no label may take that shape.
    let bytes = rendered.as_bytes();
    let mut run = 0usize;
    for byte in bytes {
        let is_hex = byte.is_ascii_hexdigit();
        run = if is_hex { run + 1 } else { 0 };
        assert!(
            run < 64,
            "el diagnostico renderizo una secuencia con forma de digest"
        );
    }
}

/// `unknown` is shown as unknown: a range nobody measured reads "not
/// measured", a gate nobody waited on renders no invented average.
#[test]
fn unknown_is_shown_as_unknown() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    assert!(
        diagnostic.range.is_none(),
        "sin contadores de rango no hay lectura"
    );
    assert_eq!(diagnostic.gate.average_wait_nanos, None);
    let rendered = diagnostic.to_string();
    assert!(
        rendered.contains("not measured"),
        "el rango sin contadores se muestra como no medido"
    );
    assert!(
        rendered.contains("unknown"),
        "el promedio sin adquisiciones se muestra como unknown"
    );
}

/// The strict fallback majority is a MEASURED sighting from the range
/// accounting, and it disappears when the manifest serves the majority.
#[test]
fn the_strict_fallback_majority_is_a_measured_sighting() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let majority = RangeIntegritySnapshot {
        manifest_ranges_served: 1,
        strict_fallbacks: 3,
        blocks_read: 9,
        source_bytes_read: 100,
        bytes_served: 40,
    };
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        Some(majority),
    );
    let reading = diagnostic.range.expect("el rango medido se lee");
    assert_eq!(reading.manifest_ranges_served, 1);
    assert_eq!(reading.strict_fallbacks, 3);
    assert_eq!(reading.blocks_read, 9);
    assert_eq!(reading.source_bytes_read, 100);
    assert_eq!(reading.bytes_served, 40);
    let advice = diagnostic.the_advice();
    assert!(
        advice
            .iter()
            .any(|advice| advice.code == AdviceCode::StrictFallbackMajority),
        "la mayoria estricta medida se avista"
    );

    let manifest_majority = RangeIntegritySnapshot {
        manifest_ranges_served: 5,
        strict_fallbacks: 1,
        blocks_read: 9,
        source_bytes_read: 100,
        bytes_served: 40,
    };
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        Some(manifest_majority),
    );
    assert!(
        !diagnostic
            .the_advice()
            .iter()
            .any(|advice| advice.code == AdviceCode::StrictFallbackMajority),
        "la mayoria del manifiesto no aconseja nada"
    );
}

/// The doubled write is reported as operations SPENT (measured facts),
/// never as a throughput claim: the words of the advice do not
/// certify performance.
#[test]
fn the_doubled_write_is_reported_as_operations_spent_not_throughput() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let snapshot = WriteRouteSnapshot {
        copy_object: 2,
        upload_part_copy: 1,
        ..WriteRouteSnapshot::default()
    };
    let diagnostic = WriteRouteDiagnostic::of(
        snapshot,
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    let advice = diagnostic
        .the_advice()
        .into_iter()
        .find(|advice| advice.code == AdviceCode::WritesCopied)
        .expect("las copias medidas se avistan");
    assert_eq!(advice.evidence, &["copy_object", "upload_part_copy"]);
    for word in [
        "faster",
        "slower",
        "throughput",
        "MB/s",
        "ops/s",
        "performance",
    ] {
        assert!(
            !advice.text.contains(word),
            "el consejo no certifica rendimiento: los contadores son hechos"
        );
    }
}

/// The gate's wait advice fires only from the MEASURED nanos: an
/// acquisition with zero measured wait does not invent contention.
#[test]
fn the_gate_advice_fires_only_from_measured_waiting() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let acquisitions_without_measured_wait = WriteRouteSnapshot {
        gate_lock_waits: 7,
        gate_lock_wait_nanos: 0,
        ..WriteRouteSnapshot::default()
    };
    let diagnostic = WriteRouteDiagnostic::of(
        acquisitions_without_measured_wait,
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    assert!(
        !diagnostic
            .the_advice()
            .iter()
            .any(|advice| advice.code == AdviceCode::GateWaited),
        "adquisiciones sin espera medida no son contencion"
    );

    let measured_wait = WriteRouteSnapshot {
        gate_lock_waits: 7,
        gate_lock_wait_nanos: 3,
        ..WriteRouteSnapshot::default()
    };
    let diagnostic = WriteRouteDiagnostic::of(
        measured_wait,
        ReadRouteSnapshot::default(),
        the_limits(),
        &capabilities,
        None,
    );
    let advice = diagnostic
        .the_advice()
        .into_iter()
        .find(|advice| advice.code == AdviceCode::GateWaited)
        .expect("la espera medida se avista");
    assert_eq!(
        advice.evidence,
        &["gate_lock_waits", "gate_lock_wait_nanos"]
    );
}

/// The elapsed gate average is rendered from the measured division and
/// the diagnosis is quiet in words when the counters are quiet in
/// numbers: the operator reads one short report, reads included.
#[test]
fn the_render_is_one_short_report_with_the_declared_bounds_labeled() {
    let snapshot = WriteRouteSnapshot {
        put_object: 1,
        gate_lock_waits: 2,
        gate_lock_wait_nanos: 100,
        hashers_started: 1,
        ..WriteRouteSnapshot::default()
    };
    let reads = ReadRouteSnapshot {
        gets: 3,
        range_gets: 1,
        heads: 2,
        bytes_served: 512,
        integrity_failures: 0,
    };
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Rustfs);
    let diagnostic = WriteRouteDiagnostic::of(snapshot, reads, the_limits(), &capabilities, None);
    let rendered = diagnostic.to_string();
    assert!(rendered.contains("put_object=1"));
    assert!(rendered.contains("average wait 50 ns"));
    assert!(
        rendered.contains("get=3")
            && rendered.contains("head=2")
            && rendered.contains("range_get=1"),
        "las lecturas se renderizan con sus etiquetas: {rendered}"
    );
    assert!(
        rendered.contains("bytes_served=512"),
        "los bytes utiles servidos se renderizan: {rendered}"
    );
    assert!(
        rendered.contains("small_object_threshold=1048576"),
        "los limites se muestran como DECLARADOS"
    );
    assert!(
        rendered.contains("declared"),
        "la procedencia se rotula declarada"
    );
    assert!(
        rendered.contains("measured"),
        "los hechos se rotulan medidos"
    );
    // The whole report stays short: the diagnostic is a reading, not a
    // time series.
    assert!(
        rendered.lines().count() <= 16,
        "el diagnostico es breve: {} lineas",
        rendered.lines().count()
    );
}
