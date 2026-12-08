//! The half of a migration that is pure: the mapping of an origin onto
//! the destination the request chose, and the equality of a digest that
//! accredits a content as the one the destination already stores.
//!
//! What is checked here is the correspondence and the arithmetic, not
//! the wire: the origin and the destination may have different names,
//! and the destination travels with the origin instead of being looked
//! up again by name.

use hodei_artifacts_api::migration::{
    AssetPlan, DestinationBinding, DestinationInfo, SourceAsset, SourceRepository, build_inventory,
    destination_of, plan_assets, the_declared_checksum, the_same_content,
};
use hodei_evidence::domain::content::ContentDigest;
use serde_json::json;

fn asset(repository: &str, format: &str, path: &str, sha256: Option<&str>) -> SourceAsset {
    SourceAsset {
        repository: repository.to_string(),
        format: format.to_string(),
        path: path.to_string(),
        download_url: format!("http://origin.invalid/{repository}/{path}"),
        sha1: None,
        sha256: sha256.map(str::to_string),
        size_bytes: path.len() as u64,
    }
}

fn destination(repository: &str, format: &str, mode: &str, allowed: bool) -> DestinationInfo {
    DestinationInfo {
        repository: repository.to_string(),
        format: format.to_string(),
        mode: mode.to_string(),
        accepts_writes: mode == "hosted",
        upload_allowed: allowed,
    }
}

/// The destination the request chose for an origin, bound to it.
fn bound(source: &str, destination: DestinationInfo) -> DestinationBinding {
    DestinationBinding::new(source, destination)
}

#[test]
fn the_destination_the_request_chose_travels_with_the_origin() {
    let requested = Some(vec![json!({
        "source_repository": "upstream",
        "repository": "mirror",
    })]);
    // The resolver answers the destination of the origin.
    assert_eq!(
        destination_of(&requested, "upstream"),
        "mirror",
        "the request said where"
    );
    // The planner reads that answer: the destination is not looked up
    // again by name, so an origin and a destination with different
    // names keep their correspondence.
    let jar = asset("upstream", "raw", "tools/hello.bin", Some("aa"));
    let bindings = [bound(
        "upstream",
        destination("mirror", "raw", "hosted", true),
    )];
    let plans = plan_assets(std::slice::from_ref(&jar), &bindings);
    assert!(
        matches!(&plans[0], AssetPlan::Import { destination } if destination == "mirror"),
        "the asset is planned for the destination the request chose: {plans:?}"
    );
}

#[test]
fn an_origin_without_a_destination_is_skipped_and_says_so() {
    let jar = asset("upstream", "raw", "tools/hello.bin", Some("aa"));
    let plans = plan_assets(std::slice::from_ref(&jar), &[]);
    let AssetPlan::Skip { reason } = &plans[0] else {
        panic!("an origin without a destination is not importable");
    };
    assert!(reason.contains("does not exist"), "{reason}");
}

#[test]
fn the_inventory_names_the_destination_the_origin_is_bound_to() {
    let jar = asset("upstream", "raw", "tools/hello.bin", Some("aa"));
    let bindings = [bound(
        "upstream",
        destination("mirror", "raw", "hosted", true),
    )];
    let plans = plan_assets(std::slice::from_ref(&jar), &bindings);
    let modalities = [SourceRepository {
        name: "upstream".to_string(),
        format: "raw".to_string(),
        mode: "hosted".to_string(),
    }];
    let report = build_inventory(std::slice::from_ref(&jar), &plans, &modalities, &bindings);
    let repositories = report["repositories"].as_array().expect("a list");
    let upstream = repositories
        .iter()
        .find(|entry| entry["repository"] == "upstream")
        .expect("the origin appears");
    assert_eq!(
        upstream["destination"], "mirror",
        "the report names the destination the origin is bound to: {report}"
    );
    assert_eq!(upstream["planned"], 1, "{report}");
}

#[test]
fn the_equality_of_a_digest_is_on_its_value_and_not_on_its_text() {
    let value = "a".repeat(64);
    let stored = ContentDigest::sha256(&value);
    assert!(
        the_same_content(&value, &stored),
        "the same value in the same text is the same content"
    );
    assert!(
        the_same_content(&value.to_uppercase(), &stored),
        "the same value in another case is the same content"
    );
    assert!(
        the_same_content(&format!("sha256:{value}"), &stored),
        "the same value with the algorithm in front of it is the same content"
    );
    assert!(
        !the_same_content(&"b".repeat(64), &stored),
        "another value is another content"
    );
    assert!(
        !the_same_content("not a digest", &stored),
        "a text that declares no digest accredits nothing"
    );
    assert!(
        !the_same_content(&"ab".repeat(32), &stored),
        "a truncated digest is not the digest it pretends to be"
    );
    assert!(
        !the_same_content(&value, &ContentDigest::sha256(&"c".repeat(64))),
        "two digests of the same text and different values are not the same content"
    );
}

#[test]
fn a_declared_checksum_is_compared_as_a_value() {
    let value = "a".repeat(40);
    assert!(the_declared_checksum(&value, &value, "sha1"));
    assert!(the_declared_checksum(&value.to_uppercase(), &value, "sha1"));
    assert!(the_declared_checksum(
        &format!("sha1:{value}"),
        &value,
        "sha1"
    ));
    assert!(!the_declared_checksum(&value, &"b".repeat(40), "sha1"));
    assert!(
        !the_declared_checksum(&value, &value, "sha256"),
        "a checksum of another algorithm is another checksum"
    );
}
