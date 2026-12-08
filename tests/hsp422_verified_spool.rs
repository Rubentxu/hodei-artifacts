//! The verified spool is writable, bounded, decoupled from the durable
//! content authority, and reclaimed by preflight.
//!
//! The suite makes the serving contract of the private spool a number,
//! on the shapes the real deployments render (an S3 authority behind a
//! read-only rootfs, a declared ephemeral disk, a finite ceiling):
//!
//! 1. **Writable and decoupled.** A 2 MiB verified download — twice the
//!    small-route threshold, so the private spool is the only way it can
//!    be served — works with the spool resolved from the declared,
//!    decoupled path while the CAS place itself cannot be brought into
//!    existence: the spool is never the durable authority and never the
//!    rootfs.
//! 2. **Bounded.** The spool ceiling the product resolves when the
//!    deployment says nothing is a declared, finite number, never the
//!    declared unlimited.
//! 3. **Arithmetic without conversion refusals.** The spool budget counts
//!    in units that let any supported size convert to the semaphore's
//!    permit range: a 5 GiB need on an 8 GiB ceiling is admitted, not
//!    refused by the conversion.
//! 4. **Preflight.** The boot refuses an unwritable spool place (every
//!    download above 1 MiB stages there), reclaims the previous life's
//!    own leftovers by their exact name shape, never touches foreign
//!    files, and refuses a configuration that couples the scratch disk
//!    with the durable CAS.
//!
//! The read-only rootfs is simulated **deterministically** for any uid: the
//! place where the deployment would have to create the spool directory is
//! pre-created as a **file**, so `create_dir_all` fails with `ENOTDIR` the
//! same way it fails with `EROFS`/`EACCES` under the real read-only rootfs —
//! the spool place cannot be brought into existence, whatever the reason.
//! No container, no Dgraph, no S3: the content store is the real file CAS
//! in a temporary directory and the gate is the real joint budget.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hodei_artifacts_api::AppConfig;
use hodei_artifacts_api::upload_budget::{
    BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits,
};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_hub::verified_read::{VerifiedReadGate, VerifiedReader};

/// The small-route threshold of the transfer seam: at or under 1 MiB the
/// verdict rides the reserved buffer; above it, the private spool. The
/// 2 MiB of the oracle is twice that threshold: the spool route is the
/// only way it can be served.
const THE_SMALL_ROUTE_BYTES: u64 = 1024 * 1024;

/// The oracle's content: 2 MiB, deterministic, above the small route.
fn the_two_mib_content() -> Vec<u8> {
    (0u8..=255u8).cycle().take(2 * 1024 * 1024).collect()
}

/// The joint budget with a DECLARED finite spool ceiling, the way the
/// chart declares it: zero wait (fail closed at once),
/// a finite `Retry-After`, and a ceiling that comfortably holds the
/// oracle's 2 MiB — so these tests isolate the PLACE and the ARITHMETIC,
/// never a shortage the declaration itself would explain.
fn the_budget_with_spool_ceiling(max_spool_bytes: usize) -> Arc<UploadBudget> {
    Arc::new(UploadBudget::the_joint_budget(
        UploadBudgetLimits {
            max_metadata_bytes: 1024 * 1024,
            max_payload_bytes: 64 * 1024 * 1024,
            max_in_flight_bytes: 16 * 1024 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 2,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Balanced,
            max_concurrent_validations: 2,
            max_multipart_sessions: 2,
            max_multipart_bytes: 4 * 1024 * 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 1024 * 1024,
            max_concurrent_per_account: 0,
            max_spool_bytes,
            replicas: 2,
            per_replica_bytes: 16 * 1024 * 1024,
        },
    ))
}

/// The oracle itself: a 2 MiB verified download on the S3 profile
/// under a read-only rootfs serves, from a private spool place that has
/// nothing to do with the durable CAS.
///
/// The spool is resolved through the one resolution seam the product
/// uses, the declared path of the configuration; the CAS place cannot
/// exist (the read-only rootfs), and nothing else is mounted.
/// The durable content lives somewhere else entirely (the object store,
/// doubled here by the real file CAS in its own directory).
#[tokio::test]
async fn a_2mib_verified_download_serves_under_a_readonly_rootfs() {
    let root = tempfile::tempdir().expect("the test root is created");
    let authority = tempfile::tempdir().expect("the content authority directory is created");

    // The read-only rootfs, deterministically: the path where the profile
    // would create its spool is a FILE, so no directory can ever appear
    // under it — the same verdict the container gets from
    // `readOnlyRootFilesystem: true` when the chart mounts nothing there.
    let cas_place = root.path().join("var/lib/hodei/cas");
    std::fs::create_dir_all(cas_place.parent().expect("the CAS place has a parent"))
        .expect("the rootfs directories are laid out");
    std::fs::write(
        &cas_place,
        b"a read-only rootfs cannot create a directory here",
    )
    .expect("the read-only simulation is planted");
    // The spool, read through the ONE resolution seam the product uses
    // (`the_verified_spool_dir`): a declared, decoupled path anchored on
    // the test root exactly the way the chart anchors it on the
    // deployment's own emptyDir. The CAS place stays the read-only
    // rootfs simulation, and the spool never derives from it.
    let mut config = AppConfig::default();
    config.content.verified_spool_path = root
        .path()
        .join("mnt/hodei/verified-spool")
        .display()
        .to_string();
    let spool_dir: PathBuf = config.content.the_verified_spool_dir();

    let store = Arc::new(FileBlobStore::new(authority.path()).expect("the CAS opens"));
    let digest = store
        .put(&the_two_mib_content())
        .await
        .expect("the 2 MiB blob is stored");
    let budget = the_budget_with_spool_ceiling(8 * 1024 * 1024);
    let gate: Arc<dyn VerifiedReadGate> = budget;

    let reader = VerifiedReader::strict(store, Some(gate), &spool_dir, THE_SMALL_ROUTE_BYTES);
    let content = reader
        .the_whole(&digest, Some(the_two_mib_content().len() as u64))
        .await
        .expect(
            "the 2 MiB download must serve under a read-only rootfs: the spool is a private \
             writable place the profile declares, never the durable CAS and never the rootfs",
        );
    assert_eq!(
        content.the_length(),
        2 * 1024 * 1024,
        "the verified whole is the whole"
    );
    let served = content
        .the_interval(0, 2 * 1024 * 1024)
        .await
        .expect("the verified spool serves the bytes it verified");
    assert_eq!(served, the_two_mib_content(), "the bytes are the bytes");
}

/// The ceiling is FINITE when the deployment says nothing: an
/// undeclared disk budget must never amount to an unlimited one, and the
/// default the product resolves must be a declared, finite number.
#[test]
fn the_spool_ceiling_is_finite_when_the_deployment_says_nothing() {
    let config = AppConfig::default();
    let limits = config
        .upload_budget
        .the_joint_limits()
        .expect("the default configuration is valid");
    assert!(
        limits.max_spool_bytes > 0,
        "max_spool_bytes resolved to {} (the declared unlimited): the default spool \
         budget must be finite, not unlimited; the deployment declares nothing",
        limits.max_spool_bytes
    );
}

/// A need within the declared ceiling is never refused by the
/// semaphore's permit conversion: the spool budget counts in units that
/// let any supported size convert, so a 5 GiB verified read on an 8 GiB
/// ceiling is admitted, not `SpoolExceeds`.
#[tokio::test]
async fn a_spool_need_within_the_ceiling_is_never_refused_by_permit_conversion() {
    let ceiling = 8usize * 1024 * 1024 * 1024;
    let need = 5usize * 1024 * 1024 * 1024;
    let budget = the_budget_with_spool_ceiling(ceiling);
    let lease = budget
        .acquire_spool(need)
        .await
        .expect("5 GiB fits an 8 GiB ceiling: the arithmetic must not refuse it");
    assert_eq!(
        lease.reserved_bytes(),
        need,
        "the lease names the bytes it reserved"
    );
    drop(lease);
    // The ceiling is still whole after the lease dies.
    let again = budget
        .acquire_spool(need)
        .await
        .expect("the released reservation is reusable");
    drop(again);
}

/// The boot preflight refuses a spool place it cannot bring into
/// existence or write: every download above 1 MiB would stage there, so
/// the boot fails closed naming the path and the corrective action,
/// instead of looking healthy and failing per request.
#[test]
fn the_boot_preflight_refuses_an_unwritable_spool_place() {
    let root = tempfile::tempdir().expect("the test root is created");
    let mut config = AppConfig::default();
    // The same deterministic read-only rootfs: the place is a FILE.
    let place = root.path().join("var/hodei/verified-spool");
    std::fs::create_dir_all(place.parent().expect("the place has a parent"))
        .expect("the rootfs directories are laid out");
    std::fs::write(&place, b"a read-only rootfs cannot create a directory here")
        .expect("the read-only simulation is planted");
    config.content.verified_spool_path = place.display().to_string();
    let error = config
        .content
        .preflight_verified_spool()
        .expect_err("a spool place that cannot be created stops the boot");
    let said = error.to_string();
    assert!(
        said.contains(&place.display().to_string())
            && said.contains("HODEI_CONTENT__VERIFIED_SPOOL_PATH"),
        "the refusal names the path and the corrective action: {said}"
    );
}

/// The boot reclaims the previous life's OWN spool leftovers (the
/// exact `verified-<pid>-<nanos>-<counter>.spool` shape the strict reader
/// names its files with) and never touches anything else: a differently
/// shaped name, a foreign file, or a directory that happens to look like
/// a leftover all survive the sweep untouched.
#[test]
fn the_boot_reclaims_own_spool_leftovers_and_never_foreign_files() {
    let root = tempfile::tempdir().expect("the test root is created");
    let mut config = AppConfig::default();
    let spool = root.path().join("mnt/hodei/verified-spool");
    config.content.verified_spool_path = spool.display().to_string();
    std::fs::create_dir_all(&spool).expect("the spool place is created");
    // The previous life's own leftover: the exact shape the reader names.
    let own = spool.join("verified-4242-18e2f-1a.spool");
    std::fs::write(&own, b"verified bytes of a dead read").expect("the leftover is planted");
    // Foreign material: a differently shaped name, an operator's file,
    // and a directory wearing a leftover's name.
    let foreign_note = spool.join("verified-notes.spool");
    std::fs::write(&foreign_note, b"the operator's notes").expect("the note is planted");
    let foreign_file = spool.join("operator.txt");
    std::fs::write(&foreign_file, b"not ours").expect("the file is planted");
    let foreign_dir = spool.join("verified-9999-aa-1.spool");
    std::fs::create_dir_all(&foreign_dir).expect("the foreign directory is planted");

    let reclaimed = config
        .content
        .preflight_verified_spool()
        .expect("a writable spool place passes the preflight");
    assert_eq!(reclaimed, 1, "exactly the own leftover is reclaimed");
    assert!(!own.exists(), "the own leftover is gone");
    assert!(
        foreign_note.exists(),
        "a differently shaped name is never ours"
    );
    assert!(foreign_file.exists(), "a foreign file is never touched");
    assert!(
        foreign_dir.is_dir(),
        "a directory is never removed by the sweep"
    );
}

/// The configuration refuses a spool path that couples the scratch
/// disk with the durable CAS: neither may contain the other, and the
/// refusal names the fix.
#[test]
fn the_configuration_refuses_a_spool_path_inside_the_cas() {
    let mut config = AppConfig::default();
    config.content.cas_path = "./data/hodei.cas".to_string();
    config.content.verified_spool_path = "./data/hodei.cas/verified-spool".to_string();
    let error = config.content.validate().expect_err(
        "a spool inside the CAS couples the ephemeral scratch to the durable authority",
    );
    assert!(
        error.to_string().contains("verified_spool_path"),
        "the refusal names the spool path: {error}"
    );

    // And the other direction: a spool that would swallow the CAS.
    let mut config = AppConfig::default();
    config.content.verified_spool_path = "./data".to_string();
    let error = config
        .content
        .validate()
        .expect_err("a CAS inside the spool is the same coupling");
    assert!(
        error.to_string().contains("verified_spool_path"),
        "the refusal names the spool path: {error}"
    );

    // The decoupled default (a sibling) and a separate place are valid.
    let mut config = AppConfig::default();
    config
        .content
        .validate()
        .expect("the default spool path is a sibling of the CAS, never inside it");
    config.content.verified_spool_path = "/var/hodei/verified-spool".to_string();
    config
        .content
        .validate()
        .expect("a separate absolute place is the declared shape");
}

#[test]
fn a_missing_relative_cas_cannot_be_inside_an_existing_spool() {
    let cwd = std::env::current_dir().expect("working directory");
    let root = tempfile::tempdir_in(&cwd).expect("test directory");
    let relative_root = root.path().strip_prefix(&cwd).expect("relative directory");
    std::fs::write(root.path().join("keep"), b"test").expect("sentinel");
    let mut config = AppConfig::default();
    config.content.cas_path = relative_root.join("missing-cas").display().to_string();
    config.content.verified_spool_path = relative_root.display().to_string();
    config
        .content
        .validate()
        .expect_err("existing spool must not contain missing CAS");
    config
        .content
        .preflight_verified_spool()
        .expect_err("preflight must reject the same coupling");
    assert!(root.path().exists());
}

#[cfg(unix)]
#[test]
fn a_missing_path_with_excess_parent_dirs_past_root_is_clamped_and_rejected() {
    let root = tempfile::tempdir().expect("test root");
    let spool = root.path().join("spool");
    std::fs::create_dir_all(&spool).expect("spool directory");
    std::fs::write(spool.join("keep"), b"sentinel").expect("sentinel file");
    let canonical_spool = std::fs::canonicalize(&spool).expect("canonical spool");
    let spool_from_root = canonical_spool
        .strip_prefix("/")
        .expect("canonical path starts at root");

    // Absolute form with excess parent segments past root must clamp at `/`.
    let abs_escape = format!("/../{}/missing-cas", spool_from_root.display());
    let mut config = AppConfig::default();
    config.content.cas_path = abs_escape;
    config.content.verified_spool_path = spool.display().to_string();
    let error = config
        .content
        .validate()
        .expect_err("absolute missing CAS with /.. past root must be rejected");
    assert!(
        error.to_string().contains("verified_spool_path"),
        "refusal names verified_spool_path: {error}"
    );
    config
        .content
        .preflight_verified_spool()
        .expect_err("preflight must reject absolute missing CAS with /.. past root");

    // Relative form climbing past root by an odd number of extra `..` segments
    // must also clamp at `/` rather than retaining a literal `..` segment.
    let cwd = std::env::current_dir().expect("working directory");
    let depth = cwd
        .components()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .count();
    let mut rel_escape = PathBuf::new();
    for _ in 0..=depth {
        rel_escape.push("..");
    }
    rel_escape.push(spool_from_root);
    rel_escape.push("missing-cas");
    let mut config = AppConfig::default();
    config.content.cas_path = rel_escape.display().to_string();
    config.content.verified_spool_path = spool.display().to_string();
    let error = config
        .content
        .validate()
        .expect_err("relative missing CAS climbing past root must be rejected");
    assert!(
        error.to_string().contains("verified_spool_path"),
        "refusal names verified_spool_path: {error}"
    );
    config
        .content
        .preflight_verified_spool()
        .expect_err("preflight must reject relative missing CAS climbing past root");
    assert!(spool.exists());
}

#[cfg(unix)]
#[test]
fn hot_cache_path_resolves_relative_and_root_clamped_missing_paths() {
    let cwd = std::env::current_dir().expect("working directory");
    let root = tempfile::tempdir_in(&cwd).expect("test directory");
    let relative_root = root.path().strip_prefix(&cwd).expect("relative directory");

    // Existing relative hot_cache.path containing a missing relative cas_path.
    let mut config = AppConfig::default();
    config.content.cas_path = relative_root.join("missing-cas").display().to_string();
    config.content.hot_cache.enabled = true;
    config.content.hot_cache.path = Some(relative_root.display().to_string());
    let error = config
        .content
        .validate()
        .expect_err("existing hot_cache.path must not contain missing relative CAS");
    assert!(
        error.to_string().contains("hot_cache.path"),
        "refusal names hot_cache.path: {error}"
    );

    // Missing hot_cache.path targeting an existing CAS via `/..` past root.
    let canonical_cas = std::fs::canonicalize(root.path()).expect("canonical cas");
    let cas_from_root = canonical_cas
        .strip_prefix("/")
        .expect("canonical path starts at root");
    let mut config = AppConfig::default();
    config.content.cas_path = canonical_cas.display().to_string();
    config.content.hot_cache.enabled = true;
    config.content.hot_cache.path = Some(format!("/../{}/missing-cache", cas_from_root.display()));
    let error = config
        .content
        .validate()
        .expect_err("missing hot_cache.path with /.. past root inside CAS must be rejected");
    assert!(
        error.to_string().contains("hot_cache.path"),
        "refusal names hot_cache.path: {error}"
    );
}

/// A declared ceiling is only refused when no single admission
/// could ever convert it to permits; everything the deployment can name
/// below that bound is accepted, and the undeclared default resolves to
/// the product's finite ceiling, never to the declared unlimited.
#[test]
fn the_declared_spool_ceiling_is_validated_by_what_permits_can_express() {
    let config = AppConfig::default();
    let limits = config
        .upload_budget
        .the_joint_limits()
        .expect("the default configuration is valid");
    assert_eq!(
        limits.max_spool_bytes,
        hodei_artifacts_api::upload_budget::DEFAULT_MAX_SPOOL_BYTES,
        "the undeclared ceiling resolves to the product's finite default"
    );

    // 8 GiB is a supported ceiling: it converts, it validates.
    let mut config = AppConfig::default();
    config.upload_budget.max_spool_bytes = Some(8 * 1024 * 1024 * 1024);
    config
        .upload_budget
        .validate(config.server.max_body_size)
        .expect("8 GiB is inside the permit range");

    // Past `u32::MAX` permits of 1 MiB, a single admission inside the
    // ceiling could not convert: the declaration itself is refused.
    let mut config = AppConfig::default();
    config.upload_budget.max_spool_bytes = Some((u32::MAX as usize + 1) * 1024 * 1024);
    let error = config
        .upload_budget
        .validate(config.server.max_body_size)
        .expect_err("an unconvertible ceiling is refused with the bound named");
    assert!(
        error.to_string().contains("max_spool_bytes"),
        "the refusal names the field: {error}"
    );

    // The explicit `0` stays the declared unlimited, and it is valid.
    let mut config = AppConfig::default();
    config.upload_budget.max_spool_bytes = Some(0);
    config
        .upload_budget
        .validate(config.server.max_body_size)
        .expect("the explicit declared unlimited is a legitimate choice");
}

/// A traversal form of the declared spool path is judged by where it
/// RESOLVES, not by how it is spelled. A `..` that lands inside the
/// durable CAS is refused even when the final component does not exist
/// yet — the shape a bare-metal deployment declares before its volume is
/// created, where canonicalization cannot run, so the guard resolves the
/// components lexically. A sibling traversal that lands OUTSIDE the CAS
/// keeps passing, so the guard closes exactly the coupling it exists to
/// refuse and nothing more.
#[test]
fn a_spool_traversal_is_judged_by_where_it_resolves_not_how_it_is_spelled() {
    let root = tempfile::tempdir().expect("the test root is created");
    let cas = root.path().join("data/hodei.cas");
    std::fs::create_dir_all(&cas).expect("the CAS directory exists");

    // The escape: the final component does not exist yet, so the place
    // cannot be canonicalized; the traversal form must still be refused,
    // and the boot must not proceed past the preflight either.
    let mut config = AppConfig::default();
    config.content.cas_path = cas.display().to_string();
    config.content.verified_spool_path = root
        .path()
        .join("data/../data/hodei.cas/spool")
        .display()
        .to_string();
    let error = config
        .content
        .validate()
        .expect_err("a traversal that lands inside the CAS is refused before the boot");
    assert!(
        error.to_string().contains("verified_spool_path"),
        "the refusal names the spool path: {error}"
    );
    config
        .content
        .preflight_verified_spool()
        .expect_err("the boot never proceeds past the preflight on the same coupling");
    assert_eq!(
        cas.read_dir().expect("the CAS is readable").count(),
        0,
        "the place the preflight made inside the CAS is removed best effort"
    );

    // The sibling: the same traversal shape that lands OUTSIDE the CAS
    // keeps passing, and the preflight creates exactly the resolved
    // sibling, never anything inside the CAS.
    let mut config = AppConfig::default();
    config.content.cas_path = cas.display().to_string();
    config.content.verified_spool_path = root
        .path()
        .join("data/../data/hodei.verified-spool")
        .display()
        .to_string();
    config
        .content
        .validate()
        .expect("a traversal that lands outside the CAS is the declared shape");
    config
        .content
        .preflight_verified_spool()
        .expect("the sibling spool is created outside the CAS");
    let sibling = root.path().join("data/hodei.verified-spool");
    assert!(
        sibling.is_dir(),
        "the spool is created at the resolved sibling path"
    );
    assert_eq!(
        cas.read_dir().expect("the CAS is readable").count(),
        0,
        "the CAS stays empty: nothing was ever created inside it"
    );
}

/// The containment verdict of the preflight is taken against the
/// filesystem's OWN truth, once the directory exists: a declared path
/// whose existing ancestor is an alias (a symlink) into the durable CAS
/// looks decoupled to any spelling-level comparison, and is refused after
/// the creation with both canonical paths named — and the place it just
/// made inside the CAS is removed best effort (only while empty).
#[test]
fn the_preflight_judges_the_containment_on_the_filesystems_own_truth() {
    let root = tempfile::tempdir().expect("the test root is created");
    let cas = root.path().join("data/hodei.cas");
    std::fs::create_dir_all(&cas).expect("the CAS directory exists");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&cas, root.path().join("data/alias"))
        .expect("the alias into the CAS");
    #[cfg(not(unix))]
    panic!("the alias test needs a filesystem with symlinks");
    let mut config = AppConfig::default();
    config.content.cas_path = cas.display().to_string();
    config.content.verified_spool_path = root.path().join("data/alias/spool").display().to_string();
    // Before the spool exists the declaration looks decoupled: no
    // spelling of the declared path mentions the CAS.
    config
        .content
        .validate()
        .expect("the declared form is decoupled by spelling before the place exists");
    // The truth comes with the creation: the alias resolves into the CAS
    // and the preflight refuses it.
    let error = config
        .content
        .preflight_verified_spool()
        .expect_err("the spool must never land inside the CAS through an alias");
    let said = error.to_string();
    assert!(
        said.contains("Verified spool directory") && said.contains("resolves inside"),
        "the refusal names the resolved place and the CAS: {said}"
    );
    assert_eq!(
        cas.read_dir().expect("the CAS is readable").count(),
        0,
        "the place the preflight made inside the CAS is removed best effort"
    );
}
