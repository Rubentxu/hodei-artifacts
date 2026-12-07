//! HSP-415 — AC#1's zero-occupancy-after-cancellation focal: a write
//! that is cancelled (its session dropped without committing) gives
//! back every permit it took, and the joint plane reads CALM in the
//! pulse the diagnostic consumes. No object store is touched: the
//! session is lazy, so the whole scenario is offline.
//!
//! The budget, its pulse and the adapter live in the root crate; the
//! store lives in `hodei-hub-s3`. This target is the only place both
//! sides meet.

use std::sync::Arc;
use std::time::Duration;

use hodei_artifacts_api::upload_budget::{
    BudgetProfile, DataPlaneLimits, MultipartBudgetAdapter, UploadBudget, UploadBudgetLimits,
};
use hodei_hub::blob::BlobStore;
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

/// The joint plane of this battery: a pool of 16 MiB (two in-flight
/// sessions of the default 8 MiB part fit with room to see the
/// difference), two session slots.
const THE_POOL: usize = 16 * 1024 * 1024;

fn the_joint_budget() -> UploadBudget {
    UploadBudget::the_joint_budget(
        UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: THE_POOL,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 1,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Lean,
            max_concurrent_validations: 1,
            max_multipart_sessions: 2,
            max_multipart_bytes: THE_POOL,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 1024 * 1024,
            max_concurrent_per_account: 0,
            max_spool_bytes: 0,
            replicas: 1,
            per_replica_bytes: THE_POOL,
        },
    )
}

fn the_store(budget: UploadBudget) -> S3BlobStore {
    let client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build(),
    );
    S3BlobStore::new(
        client,
        S3BlobConfig::new("cancel-bucket")
            .with_profile(S3BackendProfile::Unknown)
            .with_budget(Arc::new(MultipartBudgetAdapter::new(budget))),
    )
    .expect("el almacen abre sin red")
}

/// A write cancelled mid-flight leaves the joint plane exactly as it
/// found it: the session slot and the part-being-built bytes are back,
/// and the pulse names NO saturation, during or after. The occupancy
/// in between is the proof the permit was really taken.
#[tokio::test]
async fn a_cancelled_write_leaves_the_joint_plane_calm() {
    let budget = the_joint_budget();
    let store = the_store(budget.clone());
    let part_size = store.the_write_route_limits().part_size;

    let before = budget.the_budget_pulse();
    assert_eq!(
        before.available_pool_bytes, THE_POOL,
        "la pool arranca llena"
    );
    assert_eq!(before.available_multipart_sessions, Some(2));
    assert_eq!(before.available_multipart_bytes, Some(THE_POOL));
    assert!(
        before.the_saturation().is_empty(),
        "el plano arranca en calma"
    );

    // The write begins: one session slot and the part-being-built
    // reservation leave the joint plane BEFORE any byte flies (the
    // session is lazy; the object store is never touched).
    let mut session = store.begin().await.expect("la sesion abre sin red");
    session
        .append(b"some bytes that buffer in process")
        .await
        .expect("los bytes se almacenan en el buffer");

    let during = budget.the_budget_pulse();
    assert_eq!(
        during.available_pool_bytes,
        THE_POOL - part_size,
        "la reserva de la parte en construccion se ve en la pool"
    );
    assert_eq!(
        during.available_multipart_sessions,
        Some(1),
        "el slot de la sesion viva se ve en el pulso"
    );
    assert_eq!(
        during.available_multipart_bytes,
        Some(THE_POOL - part_size),
        "la cuota multipart ve la misma reserva"
    );
    assert!(
        during.the_saturation().is_empty(),
        "una escritura en vuelo es ocupacion medida, no saturacion: {during:?}"
    );

    // The write is CANCELLED: the session dies without committing.
    // Whatever way it dies, every permit returns.
    drop(session);

    let after = budget.the_budget_pulse();
    assert_eq!(
        after.available_pool_bytes, THE_POOL,
        "la pool queda como la encontro la escritura"
    );
    assert_eq!(
        after.available_multipart_sessions,
        Some(2),
        "el slot vuelve al morir la sesion"
    );
    assert_eq!(
        after.available_multipart_bytes,
        Some(THE_POOL),
        "la cuota multipart vuelve entera"
    );
    assert!(
        after.the_saturation().is_empty(),
        "tras la cancelacion el plano esta en calma"
    );
    assert_eq!(
        before, after,
        "la ocupacion cero tras cancelacion es el AC#1 literal"
    );
}

/// A saturated admission was NEVER occupied: a session that cannot
/// open names its refusal before any permit moves, and the plane was
/// never disturbed.
#[tokio::test]
async fn a_refused_session_never_disturbed_the_plane() {
    let budget = UploadBudget::the_joint_budget(
        UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: THE_POOL,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 1,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Lean,
            max_concurrent_validations: 1,
            max_multipart_sessions: 1,
            max_multipart_bytes: THE_POOL,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 1024 * 1024,
            max_concurrent_per_account: 0,
            max_spool_bytes: 0,
            replicas: 1,
            per_replica_bytes: THE_POOL,
        },
    );
    let store = the_store(budget.clone());

    let _holder = store.begin().await.expect("la primera sesion abre");
    let verdict = match store.begin().await {
        Err(error) => error,
        Ok(_) => panic!("la segunda sesion no cabe en la clase de una"),
    };
    assert!(
        matches!(verdict, hodei_hub::BlobError::Unavailable { .. }),
        "la saturacion es una negativa nombrada, no un pánico: {verdict}"
    );

    let pulse = budget.the_budget_pulse();
    assert_eq!(
        pulse.available_pool_bytes,
        THE_POOL - store.the_write_route_limits().part_size,
        "solo la sesion viva ocupa"
    );
    assert_eq!(pulse.available_multipart_sessions, Some(0));
    assert!(
        pulse
            .the_saturation()
            .contains(&hodei_artifacts_api::upload_budget::SaturationNote::MultipartSessions),
        "la clase de sesiones a cero se nombra: {pulse:?}"
    );

    drop(_holder);
    let pulse = budget.the_budget_pulse();
    assert_eq!(pulse.available_multipart_sessions, Some(1));
    assert!(
        pulse.the_saturation().is_empty(),
        "liberada la sesion, la clase vuelve a la calma"
    );
}
