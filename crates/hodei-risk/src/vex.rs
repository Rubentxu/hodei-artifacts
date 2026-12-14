//! The model of VEX, the statements that say what a vulnerability does not
//! affect.
//!
//! A VEX statement is a claim about a vulnerability and a product. The
//! `verified` flag is supplied with the statement; this model does not itself
//! authenticate the issuer or verify a signature.
//!
//! An unverified `not_affected` or `fixed` statement does not change a
//! finding. Applying it does not retain the statement in the finding: a
//! caller that needs to show the claim must retain it separately. The flag
//! alone does not establish version applicability, validity or withdrawal.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a VEX statement declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VexStatus {
    /// The product is not affected.
    NotAffected,
    /// The product is affected.
    Affected,
    /// The product was fixed.
    Fixed,
    /// Nobody knows yet.
    UnderInvestigation,
}

impl VexStatus {
    /// The name of the status.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotAffected => "not_affected",
            Self::Affected => "affected",
            Self::Fixed => "fixed",
            Self::UnderInvestigation => "under_investigation",
        }
    }
}

/// Why a statement says what it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VexJustification {
    /// The code is not there.
    ComponentNotPresent,
    /// The code is there but the vulnerable path is not.
    VulnerableCodeNotPresent,
    /// The code is there and the vulnerable path is not reachable.
    VulnerableCodeNotReachable,
    /// The code is there and the vulnerable path is reachable.
    VulnerableCodeReachable,
    /// The vulnerability was mitigated another way.
    InlineMitigationsAlreadyExist,
}

/// A VEX statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VexStatement {
    /// The identifier of the statement.
    ///
    /// Not every producer writes one, and a statement without an
    /// identifier is still a statement: the reader gives it the name it
    /// was asked for.
    #[serde(default)]
    pub id: String,
    /// The vulnerability the statement is about.
    ///
    /// OpenVEX writes it as an object with a name and other producers
    /// write it as a plain string. Both are read.
    #[serde(deserialize_with = "read_identifier")]
    pub vulnerability: String,
    /// The products the statement is about.
    ///
    /// OpenVEX writes a product as an object with an `@id`, and other
    /// producers write it as a plain string. Both are read, because the
    /// format is the same thing written two ways and not two formats.
    #[serde(deserialize_with = "read_products")]
    pub products: Vec<String>,
    /// What it declares.
    pub status: VexStatus,
    /// Why it declares it.
    #[serde(default)]
    pub justification: Option<VexJustification>,
    /// The moment the statement was made.
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
    /// A caller-supplied verification flag; this model does not verify it.
    ///
    /// An unverified `not_affected` or `fixed` statement does not change a
    /// finding. The caller must retain the claim separately if needed.
    #[serde(default)]
    pub verified: bool,
    /// Who made the statement, as the document wrote it.
    ///
    /// OpenVEX carries the author at the document level. A statement
    /// whose author is not known is a statement that cannot be checked
    /// against the authors the platform trusts, and that is said out
    /// loud rather than smoothed away.
    #[serde(default)]
    pub author: Option<String>,
}

impl VexStatement {
    /// A statement that does not affect a component.
    pub fn not_affected(
        id: impl Into<String>,
        component: impl Into<String>,
        status: VexStatus,
        verified: bool,
    ) -> Self {
        Self {
            id: id.into(),
            vulnerability: String::new(),
            products: vec![component.into()],
            status,
            justification: None,
            timestamp: None,
            verified,
            author: None,
        }
    }

    /// Whether the statement is about a component.
    ///
    /// The comparison understands the two ways the same package is
    /// written: a VEX names the product by its PURL and the finding
    /// names it by its coordinates. They are the same package, and a
    /// statement that is not recognised is a statement that does not
    /// apply -- which is the safe direction, because the finding stays.
    pub fn does_not_apply_to(&self, component: &str) -> bool {
        !self
            .products
            .iter()
            .any(|product| product_matches(product, component))
    }

    /// Whether the statement was verified.
    pub fn is_verified(&self) -> bool {
        self.verified
    }

    /// The reasons a statement is not valid, checked one by one.
    ///
    /// A statement is valid when it has a subject (the vulnerability it
    /// is about), a scope (the products it covers), a reason (the
    /// justification it declares), an author (the name the document
    /// says made it), and that author is one the platform recognizes
    /// when the platform recognizes any.
    ///
    /// The reasons are a LIST and not a boolean, because "the document
    /// did not say who wrote it" and "the statement covers nothing" are
    /// two different things a reader needs told apart.
    pub fn invalid_because(
        &self,
        vulnerability: &str,
        component: &str,
        trusted_authors: Option<&[&str]>,
    ) -> Vec<String> {
        let mut reasons = Vec::new();

        if self.vulnerability.is_empty() {
            reasons.push("the statement has no subject".to_string());
        } else if self.vulnerability != vulnerability {
            reasons.push(format!(
                "the statement is about {} and not about {vulnerability}",
                self.vulnerability
            ));
        }

        if self.products.is_empty() {
            reasons.push("the statement has no scope".to_string());
        } else if self.does_not_apply_to(component) {
            reasons.push(format!(
                "the statement does not cover the component {component}"
            ));
        }

        match self.status {
            // The statuses that say the vulnerability does not apply
            // have to say WHY; an empty reason is the statement the
            // finding must not accept.
            VexStatus::NotAffected | VexStatus::Fixed | VexStatus::Affected => {
                if self.justification.is_none() {
                    reasons.push("the statement gives no justification".to_string());
                }
            }
            // Under investigation says nothing about the finding, and
            // asks for nothing.
            VexStatus::UnderInvestigation => {}
        }

        let Some(author) = self
            .author
            .as_deref()
            .filter(|author| !author.trim().is_empty())
        else {
            reasons.push("the document does not say who made the statement".to_string());
            return reasons;
        };

        if let Some(trusted) = trusted_authors
            && !trusted.iter().any(|trusted| trusted == &author)
        {
            reasons.push(format!(
                "the author {author} is not one the platform trusts"
            ));
        }

        reasons
    }

    /// Whether the statement is valid for the finding it is asked about.
    pub fn is_valid_for(
        &self,
        vulnerability: &str,
        component: &str,
        trusted_authors: Option<&[&str]>,
    ) -> bool {
        self.invalid_because(vulnerability, component, trusted_authors)
            .is_empty()
    }
}

/// Reads a VEX statement from an OpenVEX document.
///
/// The document that OpenVEX defines has the statements under `statements`.
/// Hodei reads the one that carries the identifier it is asked for.
pub fn read_vex(document: &str, id: &str) -> Result<VexStatement, VexError> {
    let parsed: serde_json::Value = serde_json::from_str(document).map_err(|error| VexError {
        reason: format!("the document is not a VEX document: {error}"),
    })?;

    let statements = parsed
        .get("statements")
        .and_then(|value| value.as_array())
        .ok_or_else(|| VexError {
            reason: "the document has no statements".to_string(),
        })?;

    let statement = statements
        .iter()
        .find(|statement| {
            statement
                .get("vulnerability")
                .and_then(|value| match value {
                    serde_json::Value::String(text) => Some(text.as_str()),
                    other => other.get("name").and_then(|name| name.as_str()),
                })
                .is_some_and(|vulnerability| vulnerability == id)
                || statement
                    .get("@id")
                    .and_then(|value| value.as_str())
                    .is_some_and(|identifier| identifier == id)
        })
        .ok_or_else(|| VexError {
            reason: format!("the document has no statement about {id}"),
        })?;

    let mut statement: VexStatement =
        serde_json::from_value(statement.clone()).map_err(|error| VexError {
            reason: format!("the statement is not a VEX statement: {error}"),
        })?;
    if statement.id.is_empty() {
        statement.id = id.to_string();
    }

    // The author of the statement is the author of the document, which
    // OpenVEX carries once at the top level. A statement whose document
    // does not name an author keeps the absence: the validity check says
    // the author is not known instead of inventing one.
    if statement.author.is_none() {
        statement.author = parsed
            .get("author")
            .and_then(|value| match value {
                serde_json::Value::String(text) => Some(text.as_str()),
                other => other
                    .get("@id")
                    .and_then(|id| id.as_str())
                    .or_else(|| other.get("name").and_then(|name| name.as_str())),
            })
            .map(str::to_string);
    }
    Ok(statement)
}

/// The validity an acceptance carries: when the platform accepted the
/// statement, until when the acceptance speaks, and whether it was
/// withdrawn.
///
/// A statement without a validity the platform could stand behind is
/// not accepted at all; a withdrawal recorded here is what makes the
/// statement stop counting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VexValidity {
    /// The moment the platform accepted the statement.
    pub accepted_at: DateTime<Utc>,
    /// Until when the acceptance is in force. An acceptance without a
    /// horizon is never granted.
    pub valid_until: DateTime<Utc>,
    /// When the acceptance was withdrawn, if it was. A withdrawn
    /// acceptance is not in force from that moment on.
    #[serde(default)]
    pub withdrawn_at: Option<DateTime<Utc>>,
}

/// A statement the platform accepted, with the bindings the acceptance
/// checked and the validity it carries.
///
/// The acceptance is the unit the exposure dimension reads: what is in
/// force speaks for the subject, what lapsed does not, and every
/// acceptance names the versions it was checked against so a reader
/// can judge whether the claim still applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VexAcceptance {
    /// The statement that was accepted.
    pub statement: VexStatement,
    /// The version of the product the statement was accepted for.
    pub product_version: String,
    /// The version of the advisory data the statement was checked
    /// against.
    pub advisory_data_version: String,
    /// The validity of the acceptance.
    pub validity: VexValidity,
}

impl VexAcceptance {
    /// Whether the acceptance is in force at a moment: not withdrawn,
    /// and its validity has not ended.
    pub fn is_in_force_at(&self, now: DateTime<Utc>) -> bool {
        self.validity.withdrawn_at.is_none() && self.validity.valid_until > now
    }

    /// Withdraws the acceptance: from the moment recorded, what the
    /// statement declared does not speak for the subject anymore, and
    /// a result rebuilt from the acceptances reflects it.
    ///
    /// Withdrawing twice keeps the first withdrawal: the moment the
    /// force ended is the first moment it ended.
    pub fn withdraw(&mut self, at: DateTime<Utc>) {
        if self.validity.withdrawn_at.is_none() {
            self.validity.withdrawn_at = Some(at);
        }
    }

    /// Why the acceptance is not in force at a moment, when it is not.
    ///
    /// The reasons are said in words a report can carry: a reader that
    /// sees the statement does not count anymore deserves to know
    /// whether its validity ended or it was withdrawn.
    pub fn lapsed_because(&self, now: DateTime<Utc>) -> Option<String> {
        if let Some(withdrawn_at) = self.validity.withdrawn_at {
            return Some(format!(
                "withdrawn at {}",
                withdrawn_at.to_rfc3339(),
            ));
        }
        if self.validity.valid_until <= now {
            return Some(format!(
                "validity ended at {}",
                self.validity.valid_until.to_rfc3339(),
            ));
        }
        None
    }
}

/// Accepts a statement, or says in words why it cannot be accepted.
///
/// The checks an acceptance demands, one by one:
///
/// * the statement is valid for the vulnerability and the product it
///   is asked about, in front of the authors the platform trusts (the
///   same validity the findings already check: subject, scope,
///   justification, emitter);
/// * the statement is verified: an acceptance is a claim the platform
///   stands behind, and an unverified claim is not recorded as one;
/// * the acceptance names a horizon: a statement without a validity
///   that ends is not accepted, because a claim without a horizon
///   would speak forever;
/// * the horizon is still ahead of `now`: an acceptance whose
///   validity already ended is not granted.
///
/// A statement that cannot be accepted keeps its rejection reasons,
/// and the finding it was asked about stays as it was.
pub fn accept_vex(
    statement: VexStatement,
    vulnerability: &str,
    product: &str,
    product_version: &str,
    advisory_data_version: &str,
    valid_until: Option<DateTime<Utc>>,
    trusted_authors: Option<&[&str]>,
    now: DateTime<Utc>,
) -> Result<VexAcceptance, Vec<String>> {
    let mut reasons = statement.invalid_because(vulnerability, product, trusted_authors);
    if !statement.is_verified() {
        reasons.push("the statement is not verified, and an acceptance stands behind what it records".to_string());
    }
    let Some(valid_until) = valid_until else {
        reasons.push(
            "the statement carries no validity, and a claim without a horizon does not speak for the subject".to_string(),
        );
        return Err(reasons);
    };
    if valid_until <= now {
        reasons.push(format!(
            "the validity of the statement ended at {}",
            valid_until.to_rfc3339(),
        ));
    }
    if !reasons.is_empty() {
        return Err(reasons);
    }
    Ok(VexAcceptance {
        statement,
        product_version: product_version.to_string(),
        advisory_data_version: advisory_data_version.to_string(),
        validity: VexValidity {
            accepted_at: now,
            valid_until,
            withdrawn_at: None,
        },
    })
}

/// Whether a product of a statement is a component.
fn product_matches(product: &str, component: &str) -> bool {
    if product == component {
        return true;
    }

    // A PURL names the package inside it: `pkg:maven/org.example/lib-b@2.0.0`
    // names `org.example:lib-b`.
    let Some(rest) = product.strip_prefix("pkg:") else {
        return false;
    };
    let without_type = rest.split_once('/').map(|(_, name)| name).unwrap_or(rest);
    let name = without_type
        .split_once('@')
        .map(|(name, _)| name)
        .unwrap_or(without_type);
    let name = name.split_once('?').map(|(name, _)| name).unwrap_or(name);

    name.replace('/', ":") == component || name == component
}

/// Reads an identifier, written either as a string or as an object with a
/// name.
fn read_identifier<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(match &raw {
        serde_json::Value::String(text) => text.clone(),
        other => other
            .get("name")
            .and_then(|name| name.as_str())
            .map(str::to_string)
            .unwrap_or_default(),
    })
}

/// Reads the products of a statement, written either way.
fn read_products<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|value| match value {
            serde_json::Value::String(text) => text,
            other => other
                .get("@id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
                .unwrap_or_default(),
        })
        .collect())
}

/// Why a VEX document could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VexError {
    /// What is wrong with it.
    pub reason: String,
}

impl std::fmt::Display for VexError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for VexError {}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = r#"{
      "@context": "https://openvex.dev/ns/v0.2.0",
      "statements": [
        {
          "vulnerability": {"name": "CVE-2024-0001"},
          "products": [{"@id": "pkg:maven/org.example/lib-b@2.0.0"}],
          "status": "not_affected",
          "justification": "vulnerable_code_not_present"
        }
      ]
    }"#;

    #[test]
    fn a_statement_is_read_by_its_vulnerability() {
        let statement = read_vex(DOCUMENT, "CVE-2024-0001").expect("the document is read");
        assert_eq!(statement.status, VexStatus::NotAffected);
        assert_eq!(
            statement.justification,
            Some(VexJustification::VulnerableCodeNotPresent)
        );
    }

    #[test]
    fn a_document_without_the_statement_is_an_error() {
        let error = read_vex(DOCUMENT, "CVE-9999-9999").expect_err("it is not there");
        assert!(error.reason.contains("no statement about"));
    }

    fn a_verified_statement() -> VexStatement {
        let mut statement =
            VexStatement::not_affected("vex-1", "org.example:lib-b", VexStatus::NotAffected, true);
        statement.vulnerability = "CVE-2024-0001".to_string();
        statement.justification = Some(VexJustification::VulnerableCodeNotPresent);
        statement.author = Some("the-vendor".to_string());
        statement
    }

    /// A statement with an emitter, a subject, a scope and a horizon
    /// ahead of the moment is accepted, and it names what it was
    /// checked against.
    #[test]
    fn a_complete_statement_with_a_live_horizon_is_accepted() {
        let now = Utc::now();
        let acceptance = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now + chrono::Duration::days(30)),
            Some(&["the-vendor"]),
            now,
        )
        .expect("the statement is accepted");
        assert!(acceptance.is_in_force_at(now));
        assert_eq!(acceptance.product_version, "2.0.0");
        assert_eq!(acceptance.advisory_data_version, "ghsa-data-2026-01");
    }

    /// A statement without a horizon is not accepted: a claim without
    /// a validity would speak forever.
    #[test]
    fn a_statement_without_a_horizon_is_not_accepted() {
        let now = Utc::now();
        let error = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            None,
            Some(&["the-vendor"]),
            now,
        )
        .expect_err("the acceptance is refused");
        assert!(
            error
                .iter()
                .any(|reason| reason.contains("carries no validity")),
            "the refusal names the missing validity: {error:?}"
        );
    }

    /// A statement whose validity already ended is not accepted.
    #[test]
    fn an_expired_horizon_is_not_accepted() {
        let now = Utc::now();
        let error = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now - chrono::Duration::days(1)),
            Some(&["the-vendor"]),
            now,
        )
        .expect_err("the acceptance is refused");
        assert!(
            error
                .iter()
                .any(|reason| reason.contains("validity of the statement ended")),
            "the refusal names the ended validity: {error:?}"
        );
    }

    /// An unverified statement is not accepted, even when everything
    /// else holds: an acceptance is a claim the platform stands
    /// behind.
    #[test]
    fn an_unverified_statement_is_not_accepted() {
        let now = Utc::now();
        let mut statement = a_verified_statement();
        statement.verified = false;
        let error = accept_vex(
            statement,
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now + chrono::Duration::days(30)),
            Some(&["the-vendor"]),
            now,
        )
        .expect_err("the acceptance is refused");
        assert!(error.iter().any(|reason| reason.contains("not verified")));
    }

    /// A withdrawal takes the acceptance out of force, and the reason
    /// says when it happened. An expired acceptance is out of force
    /// for a different reason, and both are told apart.
    #[test]
    fn a_withdrawal_takes_the_acceptance_out_of_force() {
        let now = Utc::now();
        let mut acceptance = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now + chrono::Duration::days(30)),
            Some(&["the-vendor"]),
            now,
        )
        .expect("the statement is accepted");

        let withdrawn_at = now + chrono::Duration::days(1);
        acceptance.withdraw(withdrawn_at);
        assert!(
            !acceptance.is_in_force_at(withdrawn_at + chrono::Duration::minutes(1)),
            "a withdrawn acceptance is not in force after the withdrawal"
        );
        assert_eq!(
            acceptance.lapsed_because(withdrawn_at + chrono::Duration::minutes(1)),
            Some(format!("withdrawn at {}", withdrawn_at.to_rfc3339())),
        );

        let expired = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now + chrono::Duration::hours(1)),
            Some(&["the-vendor"]),
            now,
        )
        .expect("the statement is accepted");
        assert_eq!(
            expired.lapsed_because(now + chrono::Duration::hours(2)),
            Some(format!(
                "validity ended at {}",
                (now + chrono::Duration::hours(1)).to_rfc3339()
            )),
        );
    }

    /// Withdrawing twice keeps the first withdrawal: the moment the
    /// force ended is the first moment it ended.
    #[test]
    fn a_second_withdrawal_does_not_move_the_first_moment() {
        let now = Utc::now();
        let mut acceptance = accept_vex(
            a_verified_statement(),
            "CVE-2024-0001",
            "org.example:lib-b",
            "2.0.0",
            "ghsa-data-2026-01",
            Some(now + chrono::Duration::days(30)),
            Some(&["the-vendor"]),
            now,
        )
        .expect("the statement is accepted");
        let first = now + chrono::Duration::days(1);
        let second = now + chrono::Duration::days(2);
        acceptance.withdraw(first);
        acceptance.withdraw(second);
        assert_eq!(acceptance.validity.withdrawn_at, Some(first));
    }
}
