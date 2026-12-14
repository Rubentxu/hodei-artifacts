//! The ingestion of the risk: what a vulnerability does to an artefact.
//!
//! This is where an advisory and an inventory meet. The advisory says
//! which packages and which versions are affected; the inventory says
//! which packages and which versions the artefact has. The result is a
//! list of findings, each one saying whether the artefact is affected, how
//! far the dependency is, and -- when the inventory is not there -- that
//! nobody knows.
//!
//! The ingestion never asks for anything it was not given. It does not
//! scan, it does not query a database, and it does not decide that an
//! artefact is fine because it found nothing.

use hodei_evidence::domain::standards::identity::{ExternalIdentity, IdentityNamespace};
use hodei_evidence::domain::standards::sbom::Sbom;
use hodei_evidence::standards::correlation::{
    CorrelationBasis, PurlProjection, correlate_identities, read_purl,
};
use serde::{Deserialize, Serialize};

use crate::affected::{AffectedState, DependencyKind, Finding, state_without_vex};
use crate::osv::OsvAdvisory;
use crate::version::match_version;

/// Whether the package an advisory is about and a component of the
/// inventory are the same thing.
///
/// The ingestion and the projection both have to answer it, and they
/// answer it with this one decision, so that a finding and an
/// `affected_by` relation of the graph always rest on the same ground.
/// The decision, in order:
///
/// - **Literal equality first.** When both sides write the same name,
///   they are the same thing. That is equality, not a guess, and it
///   stays.
/// - **Two PURLs, one rule.** When the advisory and the component both
///   carry a PURL, [`correlate_identities`] decides: the same canonical
///   form under the versioned rule is the same thing. A correlation that
///   does not rest on that rule --one of the two PURLs could not be
///   read-- is never a match, whatever the names look like.
/// - **One PURL, the rule of its type.** Without the PURL of the
///   component, the canonical name the PURL of the advisory carries is
///   compared with the name of the component. The canonical name is the
///   coordinates of the ecosystem, as [`canonical_component_names`] reads
///   them: a Maven artifact by its `group:artifact` however many segments
///   the group arrived in, a scoped npm package by its `@scope/name`, a
///   PyPI package by the name PEP 503 folds its PURL name into.
///
/// The comparison is exact and **fail-closed**: a PURL that cannot be
/// read names nothing, and nothing is matched by similarity. A name that
/// merely looks like another is a hint, and a hint is not a match.
pub fn package_matches_component(
    package_name: &str,
    package_purl: Option<&str>,
    component_name: &str,
    component_purl: Option<&str>,
) -> bool {
    if package_name == component_name {
        return true;
    }

    if let (Some(advisory_purl), Some(component_purl)) = (package_purl, component_purl) {
        return purls_name_the_same_thing(advisory_purl, component_purl);
    }

    let Some(advisory_purl) = package_purl else {
        return false;
    };
    let Ok(projection) = read_purl(advisory_purl) else {
        return false;
    };
    canonical_component_names(&projection)
        .iter()
        .any(|name| name == component_name)
}

/// Whether the package an advisory is about and a component of the
/// inventory are the same thing, when all the caller has is the PURL of
/// the advisory.
///
/// The PURL of the advisory names the package inside it, and that name is
/// compared with the name of the COMPONENT. Comparing it with the name of
/// the package would say that every component matches an advisory that
/// carries a PURL, because the PURL always names the package the advisory
/// is about. The name the PURL carries is read by the rule of its
/// ecosystem, so a Maven group of several segments arrives as the
/// coordinates the component is written by, and a PyPI name arrives
/// folded the way PEP 503 folds it.
///
/// A PURL that cannot be read names nothing: the answer is that it does
/// not match, never that it matches because the names look alike. The
/// comparison is exact, and it is the same decision
/// [`package_matches_component`] makes when the component carries a PURL
/// of its own.
pub fn matches_package(package: &str, component_name: &str, purl: Option<&str>) -> bool {
    package_matches_component(package, purl, component_name, None)
}

/// Whether two PURLs name the same thing under the versioned rule.
///
/// The correlation says why it says what it says, and only the verdicts
/// that rest on the canonical rule are taken: a comparison where one of
/// the two PURLs cannot be read is an unsupported identity, and an
/// unsupported identity is never a match.
fn purls_name_the_same_thing(advisory_purl: &str, component_purl: &str) -> bool {
    let advisory = ExternalIdentity::confirmed(IdentityNamespace::Purl, advisory_purl, "advisory");
    let component =
        ExternalIdentity::confirmed(IdentityNamespace::Purl, component_purl, "inventory");
    match correlate_identities(&advisory, &component) {
        Ok(correlation) => {
            correlation.same && matches!(correlation.basis, CorrelationBasis::CanonicalRule { .. })
        }
        Err(_) => false,
    }
}

/// The names a component of this ecosystem is written by, over the parts
/// the PURL was read into.
///
/// Every ecosystem writes the name of a component over the namespace and
/// the name of its PURLs in its own way, and the rule of the type is what
/// bridges the two writings:
///
/// - **maven** writes the coordinates: the group id in dots and the
///   artifact id, however many segments the group arrived in.
/// - **npm** writes the scope into the name: `@scope/name` for a scoped
///   package, the name alone for an unscoped one.
/// - **golang** writes the module path: the namespace and the name joined
///   with slashes.
/// - Every other type --**pypi**, **deb** and **rpm** among them-- is
///   named by the name the PURL carries, which for pypi is already the
///   name PEP 503 folds it into.
fn canonical_component_names(projection: &PurlProjection) -> Vec<String> {
    match projection.kind.as_str() {
        "maven" => vec![format!(
            "{}:{}",
            projection.namespace.join("."),
            projection.name
        )],
        "npm" if !projection.namespace.is_empty() => vec![format!(
            "{}/{}",
            projection.namespace.join("/"),
            projection.name
        )],
        "golang" => vec![format!(
            "{}/{}",
            projection.namespace.join("/"),
            projection.name
        )],
        _ => vec![projection.name.clone()],
    }
}

/// The component of an inventory, with the version the advisory compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryComponent {
    /// The reference of the component inside the inventory.
    pub reference: String,
    /// The name of the package.
    pub name: String,
    /// The version of the package.
    pub version: Option<String>,
    /// The PURL of the package.
    pub purl: Option<String>,
}

/// The result of ingesting an advisory against an inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskIngestion {
    /// The findings, one per component that the advisory is about.
    pub findings: Vec<Finding>,
    /// Whether the inventory was there at all.
    ///
    /// It is said out loud because its absence changes everything: without
    /// an inventory there are no findings and the state of the artefact is
    /// unknown.
    pub inventory_present: bool,
}

/// Ingests an advisory against an inventory.
///
/// The inventory may be absent, and then there is nothing to compare and
/// the answer is that nobody knows.
pub fn ingest(
    advisory: &OsvAdvisory,
    inventory: Option<&Sbom>,
    components: &[InventoryComponent],
) -> RiskIngestion {
    let Some(inventory) = inventory else {
        return RiskIngestion {
            findings: Vec::new(),
            inventory_present: false,
        };
    };

    let mut findings = Vec::new();

    for affected in &advisory.affected {
        for component in components {
            if !package_matches_component(
                &affected.package.name,
                affected.package.purl.as_deref(),
                &component.name,
                component.purl.as_deref(),
            ) {
                continue;
            }

            let dependency = dependency_of(component, inventory);
            let match_result = match &component.version {
                Some(version) => match_version(affected, version),
                None => crate::version::Match::Unknown,
            };

            findings.push(state_without_vex(
                &advisory.id,
                &component.name,
                component.version.as_deref(),
                true,
                match_result,
                dependency,
            ));
        }
    }

    RiskIngestion {
        findings,
        inventory_present: true,
    }
}

/// Whether the component is a direct dependency of the subject or a
/// transitive one.
///
/// The inventory knows: the subject depends on its direct components, and
/// each component depends on the next. A component that the subject does
/// not depend on directly is transitive.
fn dependency_of(component: &InventoryComponent, inventory: &Sbom) -> DependencyKind {
    // The subject depends on its direct components, and each component
    // depends on the next. A component that the subject does not depend
    // on directly is transitive.
    let direct = match &inventory.subject {
        Some(subject) => inventory.dependencies_of(&subject.reference),
        None => Vec::new(),
    };
    if direct
        .iter()
        .any(|reference| reference == &component.reference)
    {
        DependencyKind::Direct
    } else {
        DependencyKind::Transitive
    }
}

/// The state of an artefact with respect to an advisory.
///
/// It is `Affected` when any finding is affected, `Unaffected` when the
/// inventory was there and no finding is affected, and `Unknown` when the
/// inventory was not there or when a finding is unknown. The third one
/// wins over the second: one unknown finding among five unafffected ones
/// means that nobody can say the artefact is fine.
pub fn state_of(ingestion: &RiskIngestion) -> AffectedState {
    if !ingestion.inventory_present {
        return AffectedState::Unknown;
    }
    if ingestion
        .findings
        .iter()
        .any(|finding| finding.state == AffectedState::Affected)
    {
        return AffectedState::Affected;
    }
    if ingestion
        .findings
        .iter()
        .any(|finding| finding.state == AffectedState::Unknown)
    {
        return AffectedState::Unknown;
    }
    AffectedState::Unaffected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osv::read_osv;

    const ADVISORY: &str = r#"{
      "id": "GHSA-test-0010",
      "affected": [
        {
          "package": {"ecosystem": "Maven", "name": "org.example:lib-b"},
          "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "0"}, {"fixed": "2.0.1"}]}]
        }
      ]
    }"#;

    #[test]
    fn without_an_inventory_nobody_knows() {
        let advisory = read_osv(ADVISORY).expect("the document is read");
        let ingestion = ingest(&advisory, None, &[]);
        assert!(!ingestion.inventory_present);
        assert_eq!(state_of(&ingestion), AffectedState::Unknown);
    }
}
