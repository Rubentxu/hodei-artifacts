//! HSP-415 — the data plane's cost diagnostic (LST-12).
//!
//! The counters already exist: the write route and its gate
//! (HSP-412/414), the range integrity accounting (HSP-417), the joint
//! budgets (HSP-403). What the base lacks is the aggregation contract:
//! one readable diagnostic whose labels are a CLOSED and BOUNDED
//! vocabulary, and whose advice cites only MEASURED counters -- never
//! a declared capacity dressed up as performance.
//!
//! The battery holds that contract, offline and deterministic (a real
//! store opened against no endpoint; snapshots built from their public
//! fields):
//!
//! - the **quiet store**: a fresh store's diagnostic is all zeros, its
//!   advice empty, its backend named by the DECLARED profile;
//! - the **facts**: the diagnosis reads exactly what the counters
//!   count, no inference, no throughput;
//! - the **falsable question**: no advice may cite a declared bound as
//!   evidence; every advice names measured fields only;
//! - the **vocabulary**: labels, advice codes and saturation notes are
//!   closed sets; no digest, URL, account or secret can enter the
//!   diagnosis, and `unknown` is shown as unknown.
//!
//! RED STATE, NOT THE DELIVERY: `hodei_hub_s3::observability` does not
//! exist yet (E0432); this file fixes the verifiable contract, the
//! implementation lands in the next commit.

use hodei_hub::RangeIntegritySnapshot;
use hodei_hub_s3::observability::{
    AdviceCode, OperationLabel, THE_ADVICE_CODES, THE_LABELS, THE_MEASURED_FIELDS,
    WriteRouteDiagnostic,
};
use hodei_hub_s3::{
    CapabilityState, S3BackendProfile, S3BlobConfig, S3BlobStore, S3Capabilities, WriteRouteLimits,
    WriteRouteSnapshot,
};

/// The declared field names: provenance and bounds, NEVER evidence.
const THE_DECLARED_FIELDS: [&str; 6] = [
    "small_object_threshold",
    "part_size",
    "max_inflight_parts",
    "the_memory_per_session",
    "profile",
    "declared_by",
];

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

/// A fresh store reports a quiet diagnosis: zeros, no advice, and the
/// backend named by what the deployment DECLARED.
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

/// The diagnosis reads exactly what the counters count: every labeled
/// count is the counter's value, the gate's average is the measured
/// division, nothing is inferred.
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
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Rustfs);
    let diagnostic = WriteRouteDiagnostic::of(snapshot, the_limits(), &capabilities, None);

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
    assert_eq!(diagnostic.the_total_operations(), 14);
    assert_eq!(diagnostic.hashers_started, 2);
    assert_eq!(diagnostic.gate.acquisitions, 4);
    assert_eq!(diagnostic.gate.total_wait_nanos, 200);
    assert_eq!(
        diagnostic.gate.average_wait_nanos,
        Some(50),
        "el promedio es la division de lo medido, no una estimacion"
    );
}

/// The falsable question, closed by test: every advice cites measured
/// fields only; a declared bound never masquerades as evidence, and a
/// quiet set of counters advises nothing.
#[test]
fn the_advice_names_only_measured_evidence() {
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Aws);
    let cases = vec![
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
    for snapshot in cases {
        let diagnostic = WriteRouteDiagnostic::of(snapshot, the_limits(), &capabilities, None);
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

    // The backend provenance is the DECLARED matrix, only the words the
    // capabilities vocabulary already declares, and only the operations
    // nothing accredits (unknown included: unknown is not a pass).
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Localstack);
    let diagnostic = WriteRouteDiagnostic::of(
        WriteRouteSnapshot::default(),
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
            state,
            CapabilityState::Documented.as_str(),
            "lo documentado se acredita y no se lista"
        );
        assert_ne!(
            state,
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
    let range = RangeIntegritySnapshot {
        manifest_ranges_served: u64::MAX,
        strict_fallbacks: u64::MAX,
        blocks_read: u64::MAX,
        source_bytes_read: u64::MAX,
        bytes_served: u64::MAX,
    };
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Unknown);
    let diagnostic =
        WriteRouteDiagnostic::of(adversarial, the_limits(), &capabilities, Some(range));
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
    let diagnostic = WriteRouteDiagnostic::of(snapshot, the_limits(), &capabilities, None);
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
    let diagnostic = WriteRouteDiagnostic::of(measured_wait, the_limits(), &capabilities, None);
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
/// numbers: the operator reads one short report.
#[test]
fn the_render_is_one_short_report_with_the_declared_bounds_labeled() {
    let snapshot = WriteRouteSnapshot {
        put_object: 1,
        gate_lock_waits: 2,
        gate_lock_wait_nanos: 100,
        hashers_started: 1,
        ..WriteRouteSnapshot::default()
    };
    let capabilities = S3Capabilities::for_profile(S3BackendProfile::Rustfs);
    let diagnostic = WriteRouteDiagnostic::of(snapshot, the_limits(), &capabilities, None);
    let rendered = diagnostic.to_string();
    assert!(rendered.contains("put_object=1"));
    assert!(rendered.contains("average wait 50 ns"));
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
