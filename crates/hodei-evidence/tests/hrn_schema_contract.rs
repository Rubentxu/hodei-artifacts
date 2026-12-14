//! The served schema of the resource-name mirror.
//!
//! The mirror of `kernel::Hrn` documents the wire shape of the name the
//! capsule profile carries. The capsule contract pins the serialization
//! of the real type; this suite pins the GENERATED schema itself: if the
//! mirror ever drifted and demanded the region as required, the served
//! contract would promise a field the wire omits when empty, and this
//! suite turns red before the contract leaves the build.

use hodei_evidence::domain::capsule::HrnSchema;
use utoipa::PartialSchema;

/// The mirror requires exactly the five fields the wire always carries,
/// and never the region, which the wire omits when empty.
#[test]
fn the_served_name_mirror_does_not_require_the_region() {
    let schema = serde_json::to_value(HrnSchema::schema()).expect("the schema serializes");
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("the schema names its required fields")
        .iter()
        .map(|field| field.as_str().expect("a required field name"))
        .collect();
    assert_eq!(required.len(), 5, "five fields, not six: {required:?}");
    assert!(
        !required.contains(&"region"),
        "the region is omitted on the wire when empty; it may not be required"
    );
    for field in ["partition", "service", "account_id", "resource_type", "resource_id"] {
        assert!(required.contains(&field), "{field} is always present");
    }
}
