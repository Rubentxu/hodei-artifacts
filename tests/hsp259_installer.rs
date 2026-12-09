//! The release path, against the tools of the laboratory.
//!
//! The shell suite that proves `scripts/install.sh` verifies SHA256 and
//! OpenPGP signatures before installing and rejects tampered bundles runs as
//! a step of the pipeline, next to the other isolated scripts: it is hermetic
//! (an ephemeral key, no network, no containers) and its failure has to stop
//! the pipeline there, where the reader of the log sees the name of the
//! suite. Running it from here as well would run the same suite twice.

use std::path::PathBuf;
use std::process::Command;

/// Packages a real bundle with `package-release.sh` and `package-oci.sh`,
/// checks the binstall templates against the real artifact and installs the
/// bundle with `install.sh`.
///
/// The script exits 77 when podman or syft is missing (NOT_RUN). That is never
/// a silent green: the test fails unless `HODEI_ALLOW_NOT_RUN=1` is set, and
/// even then the NOT_RUN line is printed.
#[test]
fn real_bundle_packages_and_installs() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("bash")
        .arg(root.join("scripts/test-release-integration.sh"))
        .output()
        .expect("bash must be available to run the integration script");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => {}
        Some(77) => {
            eprintln!("NOT_RUN: real bundle integration\n{stdout}\n{stderr}");
            assert!(
                std::env::var("HODEI_ALLOW_NOT_RUN").as_deref() == Ok("1"),
                "real bundle integration is NOT_RUN (set HODEI_ALLOW_NOT_RUN=1 to accept):\n{stderr}"
            );
        }
        code => panic!("real bundle integration failed ({code:?}):\n{stdout}\n{stderr}"),
    }
}
