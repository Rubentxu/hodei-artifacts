use super::{
    RpmSnapshotKey, rpm_generation_key, rpm_namespace, rpm_snapshot_from_row, rpm_snapshot_payload,
};
use hodei_catalog::{
    BlobLocation, DigestScope, RpmCasReference, RpmRepomdChecksum, RpmRepositorySnapshot,
};
use hodei_evidence::{ContentDigest, DigestAlgorithm};

fn cas_reference(seed: u8) -> RpmCasReference {
    let digest = ContentDigest {
        algorithm: DigestAlgorithm::Sha256,
        value: format!("{:02x}", seed).repeat(32),
    };
    RpmCasReference {
        location: BlobLocation::new("acct", DigestScope::AccountPartitioned, digest),
        size_bytes: seed as u64 + 10,
    }
}

#[test]
fn rpm_snapshot_payload_round_trips_u64_upstream_revision_and_cas_references() {
    let repomd = cas_reference(1);
    let signature = cas_reference(2);
    let primary = cas_reference(3);
    let snapshot = RpmRepositorySnapshot {
        generation: 1,
        upstream_revision: u64::MAX,
        repomd_digest: repomd.location.digest.clone(),
        repomd,
        signature,
        primary: primary.clone(),
        checksums: vec![RpmRepomdChecksum {
            data_type: "primary".to_owned(),
            location: "repodata/primary.xml.gz".to_owned(),
            checksum: primary.location.digest.clone(),
            content: primary,
        }],
    };
    let payload = rpm_snapshot_payload(&snapshot).to_string();
    let row = serde_json::json!({
        "hodei.catalog.rpm_snapshot.generation": snapshot.generation,
        "hodei.catalog.rpm_snapshot.upstream_revision": snapshot.upstream_revision.to_string(),
        "hodei.catalog.rpm_snapshot.repomd_digest": format!(
            "{}:{}",
            snapshot.repomd_digest.algorithm,
            snapshot.repomd_digest.value
        ),
        "hodei.catalog.rpm_snapshot.payload": payload,
    });

    assert_eq!(rpm_snapshot_from_row(&row).unwrap(), snapshot);
}

#[test]
fn rpm_snapshot_namespaces_never_collide_across_account_repository_or_upstream() {
    let key = |account: &str, repository: &str, upstream: &str| {
        rpm_namespace(&RpmSnapshotKey {
            account: account.to_owned(),
            repository: repository.to_owned(),
            upstream_id: upstream.to_owned(),
        })
    };
    let base = key("acme", "rpm", "up");
    assert_ne!(base, key("other", "rpm", "up"));
    assert_ne!(base, key("acme", "rpm2", "up"));
    assert_ne!(base, key("acme", "rpm", "up2"));
    // The separator inside a part cannot forge another triple.
    assert_ne!(key("a|b", "c", "d"), key("a", "b|c", "d"));
    assert_ne!(rpm_generation_key(&base, 1), rpm_generation_key(&base, 2));
}
