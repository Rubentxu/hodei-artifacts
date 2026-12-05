//! The group of the MCP catalogs: one reading of several catalogs behind
//! the same dialect, with an explicit precedence (HSP-383).
//!
//! A **group of catalogs** is not another discovery service and not a
//! repository format: it is a **view** over the catalogs the account
//! already has — the private descriptor registry (the repository
//! `mcp-registry`) and the mirror of the upstream registry (the repository
//! `mcp-mirror`) — read as one listing. The group neither stores bytes nor
//! composes documents: it is an ordered list of catalogs and a read rule,
//! the same rule the group repositories of the binary formats follow.
//!
//! # The rule is the precedence
//!
//! The **order of the members** is the precedence: for one descriptor
//! (the same name and the same version), the first member that holds it
//! is the one the group serves. There is no voting and no "the most
//! recent": two readings of the same coordinates with the same
//! configuration give the same origin. That is what the statement calls
//! **stable identity** — the descriptor that comes back says where it
//! came from, and it says the same thing next time.
//!
//! # The collision is identified, not resolved in silence
//!
//! When two members hold the same name and version with **different**
//! content, the group does not choose in silence and does not merge: the
//! served descriptor is the one the precedence serves, and the answer
//! **identifies** the collision — it names the origins that were kept
//! out. What is never done is mixing: the document served is the
//! winner's document verbatim, and the packages it names are the
//! winner's packages, with the winner's transports. A descriptor whose
//! package is npm is never combined with one whose package is OCI.
//!
//! # What this module is not
//!
//! It is not the walk of the member repositories: who can read which
//! member, and in which order the leaves are visited, is the service's
//! decision (the group walk of the catalog does that, with
//! [`crate::group::Lookup::Hidden`] omitting a member the actor cannot
//! read). This module composes the **records** the readable members
//! hold, once they are in hand. It is pure: the same members in the same
//! order give the same composition, always.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Where a composed descriptor came from.
///
/// The identity of a descriptor of the group is its name, its version
/// **and its origin**: a descriptor of the private registry and one of
/// the mirror with the same name and version are two records with
/// different origins, and that is why their collision can be identified
/// at all.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "catalog", rename_all = "snake_case")]
pub enum CatalogOrigin {
    /// The private registry of the account: a descriptor this account
    /// published.
    Private,
    /// The mirror of an upstream registry: a copy this deployment
    /// synchronized, with the identifier of the upstream it was read
    /// from.
    Mirrored {
        /// The identifier of the upstream the copy was read from, as the
        /// mirror recorded it.
        upstream_id: String,
    },
}

impl CatalogOrigin {
    /// The origin of a record of the private registry.
    pub fn the_private() -> Self {
        Self::Private
    }

    /// The origin of a record of the mirror of an upstream.
    pub fn the_mirror(upstream_id: &str) -> Self {
        Self::Mirrored {
            upstream_id: upstream_id.to_string(),
        }
    }
}

/// One descriptor of one catalog, as the composition reads it.
///
/// It is the **reference** of the record, not the record: the name, the
/// version, where it came from, the digest of the document it holds and
/// the moment it was published. Whoever composes keeps the document and
/// the rest of the record where they are; the composition only decides
/// which of them the group serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    /// Where it came from.
    pub origin: CatalogOrigin,
    /// The key of the repository that holds it.
    pub member: String,
    /// The name of the server: `namespace/name`.
    pub name: String,
    /// The version of the server.
    pub version: String,
    /// The digest of the document, as the catalog of the member holds
    /// it. Two records with the same coordinates and the same digest
    /// hold the **same document**: seeing it twice is not a collision.
    pub digest: String,
    /// When it was published, as the member records it.
    pub published_at: DateTime<Utc>,
}

/// A collision that the group identified: the same name and version held
/// by two members with **different** content.
///
/// The served origin is the one the precedence serves. The kept-out
/// origins are named: a collision that nobody can see is a choice made
/// in silence, and the statement forbids that. What is never served is
/// the kept-out content: the group does not merge two documents, and the
/// packages of the served one keep their own transports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collision {
    /// The name of the server the collision is about.
    pub name: String,
    /// The version the collision is about.
    pub version: String,
    /// The origin the precedence serves.
    pub served: CatalogOrigin,
    /// The origins that hold the same coordinates with different
    /// content, in the order of the members they come from.
    pub kept_out: Vec<CatalogOrigin>,
}

/// The composition of the catalogs of a group.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Composition {
    /// The descriptors the group serves, one per name and version, in
    /// the order of the contract: by name, and then by version **as
    /// text**. The order is the listing's, and a cursor of the contract
    /// walks it without surprises.
    pub entries: Vec<CatalogEntry>,
    /// The collisions the composition identified, in the same order.
    pub collisions: Vec<Collision>,
}

impl Composition {
    /// The collision of one name and version, if there is one.
    pub fn the_collision(&self, name: &str, version: &str) -> Option<&Collision> {
        self.collisions
            .iter()
            .find(|collision| collision.name == name && collision.version == version)
    }
}

/// Composes the catalogs of a group, in the order of the precedence.
///
/// `members` are the records each readable member holds, **in the order
/// of the group's configuration**: the first list is the first member of
/// the group, and so on. A member the actor cannot read is not here at
/// all — the walk omitted it without saying whether it exists, and a
/// member that is omitted contributes nothing, neither its names nor its
/// collisions.
///
/// The rule, for one name and version at a time:
///
/// - the **first** member that holds it serves it;
/// - a later member that holds the **same document** (the same digest)
///   adds nothing: it is the same descriptor seen from two catalogs;
/// - a later member that holds **another document** is a collision, and
///   the collision is identified: the origin is named as kept out.
pub fn the_composition(members: &[Vec<CatalogEntry>]) -> Composition {
    let mut entries: Vec<CatalogEntry> = Vec::new();
    let mut collisions: Vec<Collision> = Vec::new();
    // The members each collision already named as kept out. The dedup is
    // **by member**, never by origin: two members that hold the same
    // coordinates with different content are two records, even when
    // their origin says the same upstream. A dedup by origin would
    // silence the second one, and a collision that nobody can see is a
    // choice made in silence.
    let mut named: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for member in members {
        for entry in member {
            let served = entries
                .iter()
                .find(|served| served.name == entry.name && served.version == entry.version);
            match served {
                // The coordinates are already served, by a member that
                // comes first.
                Some(served) => {
                    if served.digest != entry.digest {
                        // Different content: a collision, identified.
                        let position = collisions.iter().position(|collision| {
                            collision.name == entry.name && collision.version == entry.version
                        });
                        let collision = match position {
                            Some(position) => &mut collisions[position],
                            None => {
                                collisions.push(Collision {
                                    name: entry.name.clone(),
                                    version: entry.version.clone(),
                                    served: served.origin.clone(),
                                    kept_out: Vec::new(),
                                });
                                collisions
                                    .last_mut()
                                    .expect("the collision that was just pushed")
                            }
                        };
                        let recorded = named
                            .entry((entry.name.clone(), entry.version.clone()))
                            .or_default();
                        if !recorded.contains(&entry.member) {
                            recorded.push(entry.member.clone());
                            collision.kept_out.push(entry.origin.clone());
                        }
                    }
                }
                // The first member that holds the coordinates serves
                // them.
                None => entries.push(entry.clone()),
            }
        }
    }
    // The order of the listing is the order of the contract: by name and
    // then by version as text, whatever the order of the members was.
    entries.sort_by(|one, other| {
        one.name
            .cmp(&other.name)
            .then_with(|| one.version.cmp(&other.version))
    });
    collisions.sort_by(|one, other| {
        one.name
            .cmp(&other.name)
            .then_with(|| one.version.cmp(&other.version))
    });
    Composition {
        entries,
        collisions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// The moment every entry of the tests is published at, unless the
    /// test says another one.
    fn the_moment() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 5, 12, 0, 0).unwrap()
    }

    fn a_private_entry(name: &str, version: &str, digest: &str) -> CatalogEntry {
        CatalogEntry {
            origin: CatalogOrigin::the_private(),
            member: "mcp-registry".to_string(),
            name: name.to_string(),
            version: version.to_string(),
            digest: digest.to_string(),
            published_at: the_moment(),
        }
    }

    fn a_mirror_entry(name: &str, version: &str, digest: &str) -> CatalogEntry {
        CatalogEntry {
            origin: CatalogOrigin::the_mirror("official"),
            member: "mcp-mirror".to_string(),
            name: name.to_string(),
            version: version.to_string(),
            digest: digest.to_string(),
            published_at: the_moment(),
        }
    }

    /// The precedence serves the first member that holds the
    /// coordinates, and the listing keeps the order of the contract.
    #[test]
    fn the_first_member_that_holds_the_coordinates_serves_them() {
        let composition = the_composition(&[
            vec![a_private_entry("acme/weather", "1.0.0", "digest-a")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-a")],
        ]);
        assert_eq!(composition.entries.len(), 1, "one descriptor, seen twice");
        assert_eq!(
            composition.entries[0].origin,
            CatalogOrigin::the_private(),
            "the first member of the precedence serves"
        );
        assert!(
            composition.collisions.is_empty(),
            "the same document twice is not a collision"
        );
    }

    /// The same coordinates with different content is a collision, and
    /// the collision is identified: the served origin and the kept-out
    /// one are both named.
    #[test]
    fn a_collision_is_identified_and_not_resolved_in_silence() {
        let composition = the_composition(&[
            vec![a_private_entry("acme/weather", "1.0.0", "digest-private")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-mirror")],
        ]);
        assert_eq!(
            composition.entries[0].origin,
            CatalogOrigin::the_private(),
            "the precedence serves the first member"
        );
        let collision = composition
            .the_collision("acme/weather", "1.0.0")
            .expect("the collision is identified");
        assert_eq!(collision.served, CatalogOrigin::the_private());
        assert_eq!(
            collision.kept_out,
            vec![CatalogOrigin::the_mirror("official")],
            "the kept-out origin is named"
        );
    }

    /// The same coordinates with the same content in the other order:
    /// the mirror serves, and there is still no collision.
    #[test]
    fn the_precedence_follows_the_order_of_the_members_both_ways() {
        let composition = the_composition(&[
            vec![a_mirror_entry("acme/weather", "2.0.0", "digest-m")],
            vec![a_private_entry("acme/weather", "2.0.0", "digest-m")],
        ]);
        assert_eq!(
            composition.entries[0].origin,
            CatalogOrigin::the_mirror("official"),
            "the order of the members decides, not the kind of the catalog"
        );
        assert!(composition.collisions.is_empty());
    }

    /// Two collisions with different content on both sides: the served
    /// origin is the first member's, and both kept-out origins are
    /// named.
    #[test]
    fn every_member_that_holds_other_content_is_named_as_kept_out() {
        let third = CatalogEntry {
            origin: CatalogOrigin::the_mirror("secondary"),
            member: "mcp-mirror-2".to_string(),
            ..a_mirror_entry("acme/weather", "1.0.0", "digest-third")
        };
        let composition = the_composition(&[
            vec![a_private_entry("acme/weather", "1.0.0", "digest-private")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-mirror")],
            vec![third],
        ]);
        let collision = composition
            .the_collision("acme/weather", "1.0.0")
            .expect("the collision");
        assert_eq!(
            collision.kept_out,
            vec![
                CatalogOrigin::the_mirror("official"),
                CatalogOrigin::the_mirror("secondary"),
            ],
            "both kept-out origins are named, in the order of the members"
        );
    }

    /// Two members with the **same origin** that hold the same
    /// coordinates with different content: the collision is not
    /// silenced. The dedup is by member, never by origin: a dedup by
    /// origin would name the second member's record as the first one
    /// and hide it, and a collision that nobody can see is a choice
    /// made in silence. One member contributes the origin once (it is
    /// one origin, and the wire says origins), but both members are
    /// recorded.
    #[test]
    fn two_members_with_the_same_origin_do_not_silence_the_collision() {
        let second = CatalogEntry {
            member: "mcp-mirror-2".to_string(),
            ..a_mirror_entry("acme/weather", "1.0.0", "digest-second")
        };
        let composition = the_composition(&[
            vec![a_private_entry("acme/weather", "1.0.0", "digest-private")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-mirror")],
            vec![second],
        ]);
        let collision = composition
            .the_collision("acme/weather", "1.0.0")
            .expect("the collision is identified");
        assert_eq!(
            collision.kept_out,
            vec![
                CatalogOrigin::the_mirror("official"),
                CatalogOrigin::the_mirror("official"),
            ],
            "both members are named: the same origin twice is two records, not one"
        );

        // And the same member twice records once: a member holds one
        // record per coordinates, so seeing the same member again adds
        // nothing.
        let composition = the_composition(&[
            vec![a_private_entry("acme/weather", "1.0.0", "digest-private")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-mirror")],
            vec![a_mirror_entry("acme/weather", "1.0.0", "digest-mirror")],
        ]);
        let collision = composition
            .the_collision("acme/weather", "1.0.0")
            .expect("the collision");
        assert_eq!(collision.kept_out.len(), 1, "the same member records once");
    }

    /// The listing is in the order of the contract: by name, and then by
    /// version as text, whatever the order of the members was.
    #[test]
    fn the_listing_is_in_the_order_of_the_contract() {
        let composition = the_composition(&[
            vec![
                a_private_entry("acme/weather", "1.0.0", "d1"),
                a_private_entry("acme/zephyr", "1.0.0", "d2"),
            ],
            vec![
                a_mirror_entry("acme/aurora", "2.0.0", "d3"),
                a_mirror_entry("acme/weather", "0.9.0", "d4"),
            ],
        ]);
        let names: Vec<&str> = composition
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["acme/aurora", "acme/weather", "acme/weather", "acme/zephyr"],
            "the names are in order, and the versions of one name follow"
        );
        let versions: Vec<&str> = composition
            .entries
            .iter()
            .filter(|entry| entry.name == "acme/weather")
            .map(|entry| entry.version.as_str())
            .collect();
        assert_eq!(
            versions,
            vec!["0.9.0", "1.0.0"],
            "the versions of one name are ordered as text"
        );
    }

    /// Two readings with the same members in the same order give the
    /// same composition: the precedence is deterministic, there is no
    /// "the most recent" and no voting.
    #[test]
    fn two_readings_of_the_same_configuration_give_the_same_composition() {
        let members = vec![
            vec![
                a_private_entry("acme/weather", "1.0.0", "digest-private"),
                a_private_entry("acme/own", "3.0.0", "digest-own"),
            ],
            vec![
                a_mirror_entry("acme/weather", "1.0.0", "digest-mirror"),
                a_mirror_entry("acme/from-upstream", "1.0.0", "digest-up"),
            ],
        ];
        let first = the_composition(&members);
        let second = the_composition(&members);
        assert_eq!(first, second, "the composition is a pure function");
        // And the order of the members decides: the mirror first serves
        // the mirror's copy.
        let mirror_first = the_composition(&[members[1].clone(), members[0].clone()]);
        let weather = mirror_first
            .entries
            .iter()
            .find(|entry| entry.name == "acme/weather" && entry.version == "1.0.0")
            .expect("the descriptor");
        assert_eq!(
            weather.origin,
            CatalogOrigin::the_mirror("official"),
            "the first member of this configuration serves"
        );
    }

    /// A member that holds nothing and a group with no member at all
    /// compose to nothing: an empty group is an empty listing, not an
    /// error of the model.
    #[test]
    fn an_empty_group_composes_to_nothing() {
        let composition = the_composition(&[]);
        assert!(composition.entries.is_empty());
        assert!(composition.collisions.is_empty());
        let composition = the_composition(&[Vec::new()]);
        assert!(composition.entries.is_empty());
    }

    /// The origin goes on the wire with its shape, and comes back.
    #[test]
    fn an_origin_says_which_catalog_it_came_from() {
        let private = CatalogOrigin::the_private();
        let mirror = CatalogOrigin::the_mirror("official");
        let written = serde_json::to_value(&mirror).expect("the origin of the mirror is written");
        assert_eq!(
            written,
            serde_json::json!({ "catalog": "mirrored", "upstream_id": "official" })
        );
        let written = serde_json::to_value(&private).expect("the private origin is written");
        assert_eq!(written, serde_json::json!({ "catalog": "private" }));
    }
}
