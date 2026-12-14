//! The risk graph of Hodei: the vulnerabilities, what they affect, and the
//! case that tracks them.
//!
//! Hodei does not have a vulnerability database of its own and does not
//! scan. It reads what the producers publish --OSV for the advisories,
//! VEX for the statements that say what does not apply-- and it says when
//! it does not know something.
//!
//! # The rule that holds it all
//!
//! **The absence of evidence is not evidence of absence.** An artefact with
//! no inventory has an *unknown* state, never an *unaffected* one. A
//! version that cannot be compared is unknown, never unaffected. A VEX
//! that nobody verified does not silence a finding.
//!
//! A system that cannot say "nobody knows" ends up reporting that a
//! deployment with four hundred dependencies is fine, and that is how
//! people stop reading the reports.

#![forbid(unsafe_code)]

pub mod advisories;
pub mod affected;
pub mod case;
pub mod feed;
pub mod ingestion;
pub mod license;
pub mod osv;
pub mod ports;
pub mod projection;
pub mod traversal;
pub mod version;
pub mod vex;

pub use affected::{
    AffectedState, DependencyKind, Finding, VexReference, apply_valid_vex, apply_vex,
    state_without_vex,
};
pub use case::{
    BlastRadius, CaseEvent, CaseEventKind, CaseState, SecurityCase, VerificationCriteria,
};
pub use feed::{
    AdvisoryRecord, AirGapBundle, BundleEntry, Coverage, FeedFailure, FeedPage, FeedStatus,
    Reevaluation, RiskFeed, SyncReport, WatchedComponent, reassess,
};
pub use ingestion::{InventoryComponent, RiskIngestion, ingest, state_of};
pub use license::{
    LicenseFact, LicenseFile, LicenseLedger, LicenseOrigin, SPDX_LICENSE_LIST_VERSION, SpdxList,
    parse_expression,
};
pub use osv::{
    OSV_SCHEMA_VERSION, OsvAdvisory, OsvAffected, OsvError, OsvEvent, OsvPackage, OsvRange,
    OsvReference, read_osv,
};
pub use ports::{RiskRelationError, RiskRelationSource};
pub use projection::{component_hrn, project, vulnerability_hrn};
pub use traversal::{AffectedPath, Edge, affected_paths, blast_radius};
pub use version::{Match, explain, match_version};
pub use vex::{
    VexAcceptance, VexError, VexJustification, VexStatement, VexStatus, VexValidity, accept_vex,
    read_vex,
};
