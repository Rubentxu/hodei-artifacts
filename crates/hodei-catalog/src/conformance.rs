//! The conformance profile of every format and modality.
//!
//! [`RepositoryFormat::serves_modes`] says what this release serves, and
//! [`RepositoryFormat::served`] says what a client may create. This module
//! is the third voice of the same registry: which suites accredit each
//! cell of the matrix, so that "the release serves it" and "the release
//! proved it" are one declaration and not two.
//!
//! The matrix is not written by hand anywhere else. The capabilities
//! endpoint reads the registry, the creation of a repository validates the
//! format against the modality with [`RepositoryFormat::supports`], and
//! the meta-conformance client (the test that consumes this module)
//! selects the suites named here and checks they exist and that they
//! speak of the format and the modality they accredit. A table in a
//! document, a table in the frontend, or a list in the CI would be a
//! second truth about the same thing, and a second truth drifts.
//!
//! # The declaration names concrete cases, not words
//!
//! A suite stem alone is a file name, and a file that merely mentions a
//! word proves nothing. Every served cell declares [`ConformanceCase`]s:
//! the exact test function, the client that function drives, and the
//! modality it exercises. [`verify_case`] reads the suite on disk and
//! demands the real thing: a `#[test]` function with that name (a
//! mention in prose, a file name, or a helper is not a case), a body that
//! invokes the declared client process, and — for a composed modality — a
//! body that speaks of the modality it accredits. A group case can
//! therefore never accredit the proxy cell: the audit binds each case to
//! one cell of one modality, and a case declared for two is refused.
//!
//! # The declaration can be audited, and a fraudulent one fails
//!
//! A client of the matrix does not have to trust it. [`audit`] checks a
//! declared matrix against the declared service: a cell accredited for a
//! modality the release does not serve is a fraud ([`AuditFailure::AccreditedButNotServed`]),
//! a modality served without an accrediting suite is a promise without
//! proof ([`AuditFailure::ServedWithoutAccreditation`]), and evidence that
//! names nothing is noise ([`AuditFailure::UnknownEvidence`]). The content
//! of the evidence is checked on top of that: [`accredits`] reads the
//! suite and demands that it names the format, and the modality when the
//! modality is a composed one. A declaration that marks cargo hosted as
//! accredited by the generic proxy suite fails there: the suite does not
//! speak of cargo.
//!
//! # Declared evidence and observed results are two different facts
//!
//! What the registry says (a case exists, with a client and a modality)
//! is **declared evidence**. What a run of that case produced is an
//! **observed result**: a [`CaseObservation`] with the build SHA it ran
//! on, the client version that ran it, and the route it exercised. The
//! two are never conflated: [`verify_observation`] turns an observation
//! into a [`Verification`] for one deployment build, and a `NOT_RUN`
//! result, a failed one, or one recorded for another build verifies
//! nothing. A deployment that declares no build SHA or records no report
//! simply says, cell by cell, that nothing is verified here.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{RepositoryFormat, RepositoryMode};

/// The version of the product that this profile belongs to.
///
/// The registry is one artifact of one release: every cell it accredits
/// is accredited by the same build. The meta-conformance client stamps
/// the exact commit of the product next to this version when it writes
/// its report, so the question "which build proved this cell" has an
/// answer that is read, not remembered.
pub const PROFILE_VERSION: &str = concat!("hodei-catalog ", env!("CARGO_PKG_VERSION"));

/// What the registry declares about one cell of the matrix.
///
/// Serving a modality and accrediting it with a real native CLI client are two
/// distinct facts: a modality proven only by protocol/HTTP integration suites
/// is [`Accreditation::ProtocolOnly`], never [`Accreditation::NativeClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accreditation {
    /// The release serves the modality and at least one declared concrete
    /// case drives a real native client binary.
    NativeClient,
    /// The release serves the modality and protocol/HTTP integration suites
    /// verify it, but no declared case drives a standalone native CLI
    /// client for it yet.
    ProtocolOnly,
    /// The release refuses the modality for the format: the creation of
    /// such a repository is rejected with a dialect error, and no suite
    /// can accredit what is not served.
    NotSupported,
}

impl Accreditation {
    /// The name of the status, the one that goes to the report.
    pub fn as_str(&self) -> &'static str {
        match self {
            Accreditation::NativeClient => "NATIVE_CLIENT",
            Accreditation::ProtocolOnly => "PROTOCOL_ONLY",
            Accreditation::NotSupported => "NOT_SUPPORTED",
        }
    }

    /// The canonical snake_case name used on the HTTP wire.
    pub fn wire_str(&self) -> &'static str {
        match self {
            Accreditation::NativeClient => "native_client",
            Accreditation::ProtocolOnly => "protocol_only",
            Accreditation::NotSupported => "not_supported",
        }
    }

    /// Whether the release serves this cell.
    pub fn is_served(&self) -> bool {
        matches!(
            self,
            Accreditation::NativeClient | Accreditation::ProtocolOnly
        )
    }

    /// Whether this cell is accredited with at least one real native client.
    pub fn is_native_client_accredited(&self) -> bool {
        matches!(self, Accreditation::NativeClient)
    }
}

/// One concrete case declared as evidence for a cell.
///
/// A case is a verifiable reference, not a hint: `suite` is the
/// integration test target that holds the case, `case` is the exact name
/// of the `#[test]` function in it, `client` is the client binary that
/// function drives, and `modality` is the modality the case exercises.
/// [`verify_case`] reads the suite on disk and refuses a declaration
/// whose function is not there, whose body does not drive the client, or
/// whose body does not speak of the modality it claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConformanceCase {
    /// The integration test target (file stem) that holds the case.
    pub suite: &'static str,
    /// The exact name of the test function of the case in that suite.
    pub case: &'static str,
    /// The client binary the case drives (`curl`, `npm`, `mvn`, `skopeo`,
    /// ...). A protocol case that exercises the wire without a native
    /// client declares `http`.
    pub client: &'static str,
    /// The modality the case exercises (`hosted`, `proxy` or `group`).
    pub modality: &'static str,
}

impl ConformanceCase {
    /// The reference of the case, the way a report names it.
    pub fn reference(&self) -> String {
        format!("{}::{}", self.suite, self.case)
    }

    /// Whether the case drives a real native client for `format`, as
    /// opposed to exercising the wire at protocol level. A native case
    /// is the one whose pass has to carry the identity of the client
    /// that ran it ([`verify_observation`]): the guarantee it examines
    /// is that client, and a pass that does not say who ran stays
    /// declared support.
    pub fn is_native_for(&self, format: RepositoryFormat) -> bool {
        native_client_tools_of(format).contains(&self.client)
    }
}

/// One cell of the matrix: a format in a modality, its dialect, its
/// declarable/served flags, and what accredits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConformanceCell {
    /// The format of the cell.
    pub format: RepositoryFormat,
    /// The modality of the cell.
    pub mode: RepositoryMode,
    /// The protocol dialect spoken by this cell (never conflated with format
    /// or modality).
    pub dialect: &'static str,
    /// Whether this `(format, mode)` combination can be declared when creating
    /// a repository in this release.
    pub declarable: bool,
    /// Whether this release serves this `(format, mode)` combination.
    pub served: bool,
    /// What the registry declares about the cell.
    pub status: Accreditation,
    /// All suites that verify the cell (protocol and native client together).
    /// Empty when the cell is refused.
    pub evidence: &'static [&'static str],
    /// The concrete cases the cell declares: the verifiable references
    /// (suite, test function, client, modality) its accreditation stands
    /// on. Every case's suite is one of [`ConformanceCell::evidence`], and
    /// every case's modality is the cell's own.
    pub cases: &'static [ConformanceCase],
    /// The suites that prove the refusal of the cell in its own dialect,
    /// when a client-facing surface exists to be refused. The refusal of
    /// the configuration is proven by the meta-conformance client itself,
    /// which walks every declared combination.
    pub refusal_evidence: &'static [&'static str],
    /// The limit the cell carries, when the refusal is a decision and not
    /// an absence. Empty when there is nothing to say beyond the status.
    pub note: &'static str,
}

impl ConformanceCell {
    /// The names of every suite the cell points at, accreditation and
    /// refusal together.
    pub fn suites(&self) -> impl Iterator<Item = &'static str> {
        self.evidence
            .iter()
            .copied()
            .chain(self.refusal_evidence.iter().copied())
    }

    /// The declared cases of the cell that drive a real native client.
    ///
    /// Non-empty if and only if [`ConformanceCell::status`] is
    /// [`Accreditation::NativeClient`].
    pub fn native_client_cases(&self) -> impl Iterator<Item = &'static ConformanceCase> {
        self.cases
            .iter()
            .filter(move |case| case.is_native_for(self.format))
    }

    /// The distinct suites of the cell's native client cases.
    ///
    /// The file-stem view of [`ConformanceCell::native_client_cases`], the
    /// one the selection report and the audit read.
    pub fn native_client_evidence(&self) -> Vec<&'static str> {
        let mut stems: Vec<&'static str> = Vec::new();
        for case in self.native_client_cases() {
            if !stems.contains(&case.suite) {
                stems.push(case.suite);
            }
        }
        stems
    }

    /// How many of the cell's cases drive a native client of its format,
    /// counted per case with [`ConformanceCase::is_native_for`].
    ///
    /// The count is per case and never per cell: a mixed cell (native and
    /// protocol cases together) counts its native cases here and its
    /// protocol cases in [`ConformanceCell::protocol_case_count`], so an
    /// accreditation of one native case never inflates the other cases
    /// the cell declares (HSP-593).
    pub fn native_case_count(&self) -> usize {
        self.native_client_cases().count()
    }

    /// How many of the cell's cases exercise only the wire.
    pub fn protocol_case_count(&self) -> usize {
        self.cases.len() - self.native_case_count()
    }
}

/// The suites that verify a served cell (protocol and native client suites).
///
/// Every served modality carries its suites here: a modality that is
/// served and names no suite cannot pass [`audit`], so serving a modality
/// without proving it is not a state the registry can be in. The suites
/// are the test targets of the workspace, named by file stem, and the
/// meta-conformance client reads them from disk to be sure they exist and
/// that they speak of what they accredit.
fn evidence_of(format: RepositoryFormat, mode: RepositoryMode) -> &'static [&'static str] {
    match (format, mode) {
        (RepositoryFormat::Raw, RepositoryMode::Hosted) => &[
            "har04_raw_hosted_contract",
            "raw_conformity_uat",
            "raw_hosted_restart_contract",
        ],
        (RepositoryFormat::Raw, RepositoryMode::Proxy) => {
            &["hsp106_proxy_e2e", "hsp107_proxy_cache_e2e"]
        }
        (RepositoryFormat::Raw, RepositoryMode::Group) => &["hsp108_group_e2e"],
        (RepositoryFormat::Oci, RepositoryMode::Hosted) => &[
            "oci_push_contract",
            "oci_pull_contract",
            "oci_index_contract",
            "oci_e2e_contract",
            "hsp121_helm_oci",
        ],
        (RepositoryFormat::Oci, RepositoryMode::Proxy) => &["hsp228_oci_proxy"],
        (RepositoryFormat::Oci, RepositoryMode::Group) => &["hsp229_oci_group"],
        (RepositoryFormat::Maven2, RepositoryMode::Hosted) => {
            &["hsp109_maven_e2e", "hsp109_maven_cli"]
        }
        (RepositoryFormat::Maven2, RepositoryMode::Proxy) => &["hsp110_maven_remote_e2e"],
        (RepositoryFormat::Maven2, RepositoryMode::Group) => {
            &["hsp110_maven_remote_e2e", "hsp110_maven_cli"]
        }
        (RepositoryFormat::Npm, RepositoryMode::Hosted) => &["hsp111_npm_e2e", "hsp111_npm_cli"],
        (RepositoryFormat::Npm, RepositoryMode::Proxy) => &["hsp111_npm_e2e", "hsp111_npm_cli"],
        (RepositoryFormat::Npm, RepositoryMode::Group) => &["hsp111_npm_cli", "hsp111_npm_e2e"],
        (RepositoryFormat::PyPi, RepositoryMode::Hosted) => &["hsp112_pypi_e2e", "hsp112_pypi_cli"],
        (RepositoryFormat::PyPi, RepositoryMode::Proxy) => &["hsp112_pypi_e2e"],
        (RepositoryFormat::PyPi, RepositoryMode::Group) => {
            &["hsp112_pypi_e2e", "hsp226_pypi_registry_real"]
        }
        (RepositoryFormat::Cargo, RepositoryMode::Hosted) => {
            &["hsp119_cargo_e2e", "hsp119_cargo_cli"]
        }
        (RepositoryFormat::Cargo, RepositoryMode::Proxy) => {
            &["hsp156_cargo_proxy_e2e", "hsp156_cargo_proxy_cli"]
        }
        (RepositoryFormat::Cargo, RepositoryMode::Group) => &["hsp363_cargo_group_cli"],
        (RepositoryFormat::NuGet, RepositoryMode::Hosted) => {
            &["hsp120_nuget_e2e", "hsp120_dotnet_client"]
        }
        (RepositoryFormat::NuGet, RepositoryMode::Proxy) => &["hsp120_nuget_e2e"],
        (RepositoryFormat::NuGet, RepositoryMode::Group) => &["hsp231_nuget_group"],
        (RepositoryFormat::Go, RepositoryMode::Hosted) => &["hsp121_go_e2e", "hsp121_go_client"],
        (RepositoryFormat::Go, RepositoryMode::Proxy) => &["hsp121_go_e2e", "hsp121_go_client"],
        (RepositoryFormat::Go, RepositoryMode::Group) => &["hsp232_go_group"],
        (RepositoryFormat::Apt, RepositoryMode::Hosted) => &[
            "hsp122_apt_e2e",
            "hsp122_apt_client",
            "hsp195_apt_dgraph_it",
        ],
        // The signed mirror snapshots, the proxy precedence and the group
        // over them are exercised against a real graph in one suite: the
        // hosted cell drives the real apt-get, the composed cells are
        // verified on the wire with the real gpgv.
        (RepositoryFormat::Apt, RepositoryMode::Proxy | RepositoryMode::Group) => {
            &["hsp195_apt_dgraph_it"]
        }
        (RepositoryFormat::Rpm, RepositoryMode::Hosted) => &["hsp122_yum_e2e", "hsp122_yum_client"],
        (RepositoryFormat::Rpm, RepositoryMode::Proxy) => &["hsp235_rpm_proxy"],
        (RepositoryFormat::Rpm, RepositoryMode::Group) => &["hsp236_rpm_group"],
        (RepositoryFormat::Conan, RepositoryMode::Hosted) => &["hsp159_conan_client"],
        // The proxy is proven with the same real client: the suite installs
        // a precompiled package through the proxy with the upstream
        // answering, and offline with the cache of the proxy.
        (RepositoryFormat::Conan, RepositoryMode::Proxy) => &["hsp159_conan_client"],
        // The group is proven with the same real client: the suite resolves a
        // recipe of the account and a recipe of an upstream through one
        // remote, and the revision, the `package_id` and the package revision
        // of each one come from the member that owns them.
        (RepositoryFormat::Conan, RepositoryMode::Group) => &["hsp375_conan_group"],
        (RepositoryFormat::Galaxy, RepositoryMode::Hosted) => &["hsp217_galaxy_client"],
        // The group is proven with the same real client: the suite installs a
        // collection of the account and a collection of an upstream through
        // one server, and every version comes from the member that owns it.
        (RepositoryFormat::Galaxy, RepositoryMode::Group) => &["hsp376_galaxy_group"],
        (RepositoryFormat::Helm, RepositoryMode::Hosted) => &["hsp364_helm_client"],
        (RepositoryFormat::Helm, RepositoryMode::Proxy) => &["hsp365_helm_proxy"],
        // The group is proven with the same real client: the suite adds the
        // group to the repository, reads its composed index, pulls the chart
        // of the hosted member and the chart of the proxy member, and
        // verifies the provenance of the one that carries it.
        (RepositoryFormat::Helm, RepositoryMode::Group) => &["hsp374_helm_group"],
        (RepositoryFormat::Apm, RepositoryMode::Hosted) => &["hsp371_apm_hosted_it"],
        // The proxy is proven with the same real client: the suite
        // installs a package and a versioned dependency through the proxy
        // against a second Hodei that speaks the same APM Registry HTTP
        // API v1, and installs them again with the client cache empty and
        // the upstream gone. The protocol suite is the one that proves
        // the refusals of AC-2.
        (RepositoryFormat::Apm, RepositoryMode::Proxy) => &["hsp379_apm_proxy"],
        // The group is proven with the same real client: the suite
        // installs an internal root and a proxy dependency through the
        // group, and installs them again with the client cache empty and
        // the upstream gone. The protocol suite is the one that proves
        // the refusals of AC-2.
        (RepositoryFormat::Apm, RepositoryMode::Group) => &["hsp382_apm_group"],
        // The proxy is proven with the same real client: the suite
        // installs a collection through the proxy against a Galaxy
        // upstream that delivers the artifact through a signed
        // redirection, and again with the upstream gone. The protocol
        // suite is the one that proves the refusals of AC-2.
        (RepositoryFormat::Galaxy, RepositoryMode::Proxy) => {
            &["hsp217_galaxy_client", "hsp367_galaxy_proxy"]
        }
        // The proxy of models is proven with the real client: the suite
        // downloads a model through the proxy against an upstream hub
        // that serves the revision document and the resolve, and again
        // with the upstream gone. The negatives of the proxy (the
        // redirect that is not followed, the scope that is not crossed,
        // the digest that does not match) are inside the same case.
        (RepositoryFormat::Hf, RepositoryMode::Proxy) => &["hsp368_hf_proxy"],
        // The hosted one is proven with the real client: the suite
        // publishes a model with `hf upload` and downloads it by its
        // commit, and the bytes that are installed are the ones that
        // were published. The refusals of AC-2 (the credential, the
        // authorization, the quota and the publication that fails half
        // way) are inside the same case.
        (RepositoryFormat::Hf, RepositoryMode::Hosted) => &["hsp369_hf_hosted_client"],
        (RepositoryFormat::Terraform, RepositoryMode::Hosted) => {
            &["hsp158_terraform_modules_client"]
        }
        (RepositoryFormat::Terraform, RepositoryMode::Proxy) => {
            &["hsp157_terraform_mirror", "hsp304_terraform_init"]
        }
        _ => &[],
    }
}

/// The concrete cases the registry declares for a served cell.
///
/// Every served cell names at least one: the exact test function, the
/// client it drives, and the modality it exercises. The status of the
/// cell is derived from these, not written beside them: a cell with at
/// least one case driving a native client of the format is
/// [`Accreditation::NativeClient`], a cell whose cases only exercise the
/// wire is [`Accreditation::ProtocolOnly`], and a cell with no suites at
/// all is [`Accreditation::NotSupported`].
fn cases_of(format: RepositoryFormat, mode: RepositoryMode) -> &'static [ConformanceCase] {
    use RepositoryFormat::*;
    use RepositoryMode::*;
    match (format, mode) {
        // Raw counts curl as its real client: every case drives the real
        // HTTP client through the support `Curl` wrapper.
        (Raw, Hosted) => &[ConformanceCase {
            suite: "raw_conformity_uat",
            case: "the_content_that_is_published_comes_back_intact",
            client: "curl",
            modality: "hosted",
        }],
        (Raw, Proxy) => &[ConformanceCase {
            suite: "hsp106_proxy_e2e",
            case: "the_first_resolution_is_verified_receipted_and_then_served_as_ours",
            client: "curl",
            modality: "proxy",
        }],
        (Raw, Group) => &[ConformanceCase {
            suite: "hsp108_group_e2e",
            case: "the_first_member_that_has_the_path_wins_and_the_headers_say_which",
            client: "curl",
            modality: "group",
        }],
        (Oci, Hosted) => &[
            ConformanceCase {
                suite: "oci_push_contract",
                case: "skopeo_pushes_and_pulls_the_same_bytes",
                client: "skopeo",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "oci_push_contract",
                case: "podman_pushes_and_pulls_the_same_bytes",
                client: "podman",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "oci_index_contract",
                case: "oras_attaches_an_artifact_and_discovers_it",
                client: "oras",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "oci_e2e_contract",
                case: "podman_pushes_an_image_tags_it_and_pulls_it_back",
                client: "podman",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "oci_e2e_contract",
                case: "the_oras_pushes_an_artifact_attaches_a_sbom_and_discovers_the_referrers",
                client: "oras",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "hsp121_helm_oci",
                case: "a_chart_is_pushed_and_pulled_through_oci_with_the_bytes_preserved",
                client: "helm",
                modality: "hosted",
            },
        ],
        (Oci, Proxy) => &[
            ConformanceCase {
                suite: "hsp228_oci_proxy",
                case: "ac5_native_client_pull",
                client: "skopeo",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp228_oci_proxy",
                case: "ac5_native_client_referrers",
                client: "oras",
                modality: "proxy",
            },
        ],
        (Oci, Group) => &[ConformanceCase {
            suite: "hsp229_oci_group",
            case: "ac3_a_real_oci_client_pulls_from_the_group",
            client: "skopeo",
            modality: "group",
        }],
        (Maven2, Hosted) => &[ConformanceCase {
            suite: "hsp109_maven_cli",
            case: "mvn_deploys_and_resolves_a_release_and_a_snapshot",
            client: "mvn",
            modality: "hosted",
        }],
        // Maven resolves through the group with the real `mvn`; the direct
        // proxy is verified on the wire only, so the cell is protocol-only.
        (Maven2, Proxy) => &[ConformanceCase {
            suite: "hsp110_maven_remote_e2e",
            case: "each_proxy_sends_only_its_own_credential_and_never_the_one_of_the_caller",
            client: "http",
            modality: "proxy",
        }],
        (Maven2, Group) => &[ConformanceCase {
            suite: "hsp110_maven_cli",
            case: "mvn_resolves_through_a_group_and_again_offline_from_the_cache",
            client: "mvn",
            modality: "group",
        }],
        (Npm, Hosted) => &[ConformanceCase {
            suite: "hsp111_npm_cli",
            case: "npm_publishes_installs_tags_deprecates_and_cannot_unpublish",
            client: "npm",
            modality: "hosted",
        }],
        // HSP-593 AC2: the direct proxy is accredited with the real
        // `npm` too (HSP-361) — the case installs a scoped package
        // exclusively through the direct proxy, with the upstream
        // blocked on the second install. It existed in the suite
        // undeclared; the group cases beside it never accredited this
        // cell, and still do not: modality binds per case.
        (Npm, Proxy) => &[
            ConformanceCase {
                suite: "hsp111_npm_cli",
                case: "npm_installs_through_direct_proxy_and_its_cache_serves_when_upstream_is_blocked",
                client: "npm",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp111_npm_e2e",
                case: "proxies_and_groups_do_not_accept_publications",
                client: "http",
                modality: "proxy",
            },
        ],
        (Npm, Group) => &[ConformanceCase {
            suite: "hsp111_npm_cli",
            case: "npm_installs_through_a_group_and_again_offline_from_the_cache",
            client: "npm",
            modality: "group",
        }],
        (PyPi, Hosted) => &[ConformanceCase {
            suite: "hsp112_pypi_cli",
            case: "twine_publishes_and_pip_installs_a_wheel_and_an_sdist",
            client: "pip",
            modality: "hosted",
        }],
        // HSP-593 AC2: the direct proxy is accredited with the real
        // `pip` too — the case downloads a wheel through the proxy's
        // Simple API with an isolated client cache and serves again
        // from the proxy's cache with the upstream gone. It existed in
        // the suite undeclared; the cell stayed protocol-only while the
        // proof was already on disk.
        (PyPi, Proxy) => &[
            ConformanceCase {
                suite: "hsp112_pypi_e2e",
                case: "pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies",
                client: "pip",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp112_pypi_e2e",
                case: "a_proxy_serves_the_index_of_its_upstream_without_its_html",
                client: "http",
                modality: "proxy",
            },
        ],
        (PyPi, Group) => &[ConformanceCase {
            suite: "hsp226_pypi_registry_real",
            case: "ac1_pip_download_resolves_the_pinned_version_through_the_group",
            client: "pip",
            modality: "group",
        }],
        (Cargo, Hosted) => &[ConformanceCase {
            suite: "hsp119_cargo_cli",
            case: "cargo_publishes_adds_and_builds_against_the_registry",
            client: "cargo",
            modality: "hosted",
        }],
        (Cargo, Proxy) => &[ConformanceCase {
            suite: "hsp156_cargo_proxy_cli",
            case: "cargo_fetches_and_builds_through_the_proxy_in_network_and_offline",
            client: "cargo",
            modality: "proxy",
        }],
        (Cargo, Group) => &[ConformanceCase {
            suite: "hsp363_cargo_group_cli",
            case: "cargo_fetches_and_builds_through_the_group_from_both_members",
            client: "cargo",
            modality: "group",
        }],
        (NuGet, Hosted) => &[ConformanceCase {
            suite: "hsp120_dotnet_client",
            case: "the_real_dotnet_client_pushes_and_restores_with_the_digest_preserved",
            client: "dotnet",
            modality: "hosted",
        }],
        // HSP-593 AC2: the direct proxy is accredited with the real
        // `dotnet` too — the case restores through the proxy as the
        // only source and a second client is served from its cache. It
        // existed in the suite undeclared.
        (NuGet, Proxy) => &[
            ConformanceCase {
                suite: "hsp120_nuget_e2e",
                case: "the_real_dotnet_client_restores_through_the_proxy_and_the_cache_serves_the_second_client",
                client: "dotnet",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp120_nuget_e2e",
                case: "the_proxy_caches_the_package_and_survives_without_network",
                client: "http",
                modality: "proxy",
            },
        ],
        (NuGet, Group) => &[ConformanceCase {
            suite: "hsp231_nuget_group",
            case: "dotnet_restore_resolves_hosted_and_nuget_org_via_group_with_identical_hashes",
            client: "dotnet",
            modality: "group",
        }],
        (Go, Hosted) => &[ConformanceCase {
            suite: "hsp121_go_client",
            case: "the_real_go_client_downloads_the_published_module_with_the_digest_preserved",
            client: "go",
            modality: "hosted",
        }],
        // HSP-593 AC2: the direct proxy is accredited with the real
        // `go` too — the case downloads through the proxy and again
        // from its cache without upstream. It existed in the client
        // suite, which the proxy cell did not declare.
        (Go, Proxy) => &[
            ConformanceCase {
                suite: "hsp121_go_client",
                case: "the_real_go_client_downloads_through_the_proxy_and_again_from_its_cache_without_upstream",
                client: "go",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp121_go_e2e",
                case: "the_proxy_caches_the_module_and_survives_without_network",
                client: "http",
                modality: "proxy",
            },
        ],
        (Go, Group) => &[ConformanceCase {
            suite: "hsp232_go_group",
            case: "the_group_of_go_assembles_the_versions_and_resolves_them_from_one_member",
            client: "go",
            modality: "group",
        }],
        (Apt, Hosted) => &[
            ConformanceCase {
                suite: "hsp122_apt_client",
                case: "the_real_apt_client_installs_and_verifies_the_signed_metadata",
                client: "apt",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "hsp195_apt_dgraph_it",
                case: "the_real_apt_client_updates_and_installs_over_dgraph",
                client: "apt",
                modality: "hosted",
            },
        ],
        // The composed apt cells are verified against a real graph on the
        // wire: the proxy precedence with plain HTTP reads, and the group
        // snapshot coherence with the real gpgv verifying the served
        // signatures. HSP-593 AC2: both cells are accredited with the
        // real `apt-get` too — the direct-proxy case installs through
        // the proxy and again offline from its cache, and the group
        // case installs hosted and proxy packages through the group
        // under the Hodei signature. Both existed in the suite
        // undeclared; the gpgv and HTTP cases stay as protocol cases
        // beside them, counted per case, never as native ones.
        (Apt, Proxy) => &[
            ConformanceCase {
                suite: "hsp195_apt_dgraph_it",
                case: "the_real_apt_client_installs_via_direct_proxy_and_offline_cache",
                client: "apt",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp195_apt_dgraph_it",
                case: "hsp295_dgraph_apt_proxy_precedes_hosted_with_persisted_provenance",
                client: "http",
                modality: "proxy",
            },
        ],
        (Apt, Group) => &[
            ConformanceCase {
                suite: "hsp195_apt_dgraph_it",
                case: "the_real_apt_client_installs_via_apt_group_with_hodei_signature",
                client: "apt",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp195_apt_dgraph_it",
                case: "hsp295_dgraph_apt_group_snapshot_stays_coherent_during_publication",
                client: "gpgv",
                modality: "group",
            },
        ],
        (Rpm, Hosted) => &[ConformanceCase {
            suite: "hsp122_yum_client",
            case: "the_real_dnf_client_installs_and_verifies_the_signed_metadata",
            client: "dnf",
            modality: "hosted",
        }],
        // HSP-593 AC2: the direct proxy is accredited with the real
        // `dnf` too — the case installs a real package through the
        // direct proxy and again offline from the committed snapshot.
        // It existed in the suite undeclared.
        (Rpm, Proxy) => &[
            ConformanceCase {
                suite: "hsp235_rpm_proxy",
                case: "a_real_dnf_client_installs_through_the_direct_proxy_and_again_offline",
                client: "dnf",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp235_rpm_proxy",
                case: "the_second_download_and_offline_use_the_committed_snapshot",
                client: "http",
                modality: "proxy",
            },
        ],
        (Rpm, Group) => &[ConformanceCase {
            suite: "hsp236_rpm_group",
            case: "ac1_real_dnf_installs_hosted_and_proxy_packages_through_group_with_hodei_signature",
            client: "dnf",
            modality: "group",
        }],
        (Conan, Hosted) => &[ConformanceCase {
            suite: "hsp159_conan_client",
            case: "the_conan_client_publishes_and_resolves_by_package_id",
            client: "conan",
            modality: "hosted",
        }],
        // The conan proxy is proven with the real client too: the suite
        // installs a precompiled package through the proxy.
        (Conan, Proxy) => &[ConformanceCase {
            suite: "hsp159_conan_client",
            case: "the_conan_client_installs_a_precompiled_package_through_the_proxy",
            client: "conan",
            modality: "proxy",
        }],
        // The conan group is proven with the real client too: the suite
        // installs a recipe of the account and a recipe of an upstream
        // through one remote, and every revision comes from the member that
        // owns it.
        (Conan, Group) => &[ConformanceCase {
            suite: "hsp375_conan_group",
            case: "the_conan_client_resolves_own_and_external_recipes_through_the_group",
            client: "conan",
            modality: "group",
        }],
        (Galaxy, Hosted) => &[ConformanceCase {
            suite: "hsp217_galaxy_client",
            case: "the_galaxy_client_publishes_installs_and_verifies",
            client: "ansible",
            modality: "hosted",
        }],
        // The galaxy group is proven with the real client too: the suite
        // installs a collection of the account and a dependency that only
        // the upstream holds through one server, and the version of each
        // one comes from the member that owns it.
        (Galaxy, Group) => &[
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_galaxy_client_installs_an_own_collection_and_a_dependency_through_the_group",
                client: "ansible",
                modality: "group",
            },
            // The collisions, the failures and the refusal to publish:
            // the suite drives the real client against the group and
            // reads the wire of the refusals.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_refuses_a_collision_and_does_not_fall_back_to_another_member",
                client: "ansible",
                modality: "group",
            },
            // The listing of a member is read whole or not served: the
            // case drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_refuses_a_listing_that_it_cannot_read_whole",
                client: "http",
                modality: "group",
            },
            // The count that the upstream declares and the entries it
            // served have to be the same listing: the case drives the
            // wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_refuses_a_listing_whose_count_does_not_square_with_what_it_serves",
                client: "http",
                modality: "group",
            },
            // The listing of several pages is served under the two
            // conventions of the count: the case drives the wire of the
            // dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_serves_a_listing_of_several_pages_under_both_count_conventions",
                client: "http",
                modality: "group",
            },
            // A listing without evidence that it ends is not served: the
            // case drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_refuses_a_listing_without_evidence_that_it_ends",
                client: "http",
                modality: "group",
            },
            // The pages the group asks for do not overlap: the case
            // drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_follows_the_page_that_the_upstream_names",
                client: "http",
                modality: "group",
            },
            // The full page that the upstream named is served: the case
            // drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_serves_a_full_page_that_the_upstream_named",
                client: "http",
                modality: "group",
            },
            // A nested group is flattened into its leaves: the case
            // drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_flattens_a_nested_group_into_its_leaves",
                client: "http",
                modality: "group",
            },
            // The count the group publishes is the size of the window it
            // served: the case drives the wire of the dialect.
            ConformanceCase {
                suite: "hsp376_galaxy_group",
                case: "the_group_publishes_the_size_of_the_window_it_serves",
                client: "http",
                modality: "group",
            },
        ],
        // The galaxy proxy is proven with the real client too: the suite
        // installs a collection through the proxy against an upstream that
        // answers with a signed redirection, and again with the upstream
        // gone.
        (Galaxy, Proxy) => &[ConformanceCase {
            suite: "hsp217_galaxy_client",
            case: "the_galaxy_client_installs_through_the_proxy_and_again_without_the_upstream",
            client: "ansible",
            modality: "proxy",
        }],
        // The hf proxy is proven with the real client: the suite downloads
        // a model through the proxy and again with a clean client and
        // without egress, from the cache of the proxy.
        (Hf, Proxy) => &[ConformanceCase {
            suite: "hsp368_hf_proxy",
            case: "the_real_client_downloads_a_model_through_the_proxy",
            client: "hf",
            modality: "proxy",
        }],
        // The hosted one is proven with the real client too: the suite
        // publishes a model and downloads it by the commit the
        // publication left.
        (Hf, Hosted) => &[ConformanceCase {
            suite: "hsp369_hf_hosted_client",
            case: "the_hf_client_publishes_a_model_and_downloads_it_by_commit",
            client: "hf",
            modality: "hosted",
        }],
        (Helm, Hosted) => &[ConformanceCase {
            suite: "hsp364_helm_client",
            case: "the_helm_client_publishes_reads_the_index_and_pulls_the_exact_version",
            client: "helm",
            modality: "hosted",
        }],
        (Helm, Proxy) => &[ConformanceCase {
            suite: "hsp365_helm_proxy",
            case: "the_helm_client_updates_pulls_verifies_and_uses_offline_cache_through_proxy",
            client: "helm",
            modality: "proxy",
        }],
        // The group is proven with the real client too: the suite adds the
        // group to the repository, reads the index it composes, pulls the
        // chart of the hosted member and the chart of the proxy member, and
        // verifies the provenance of the chart that carries one.
        (Helm, Group) => &[ConformanceCase {
            suite: "hsp374_helm_group",
            case: "the_helm_client_composes_a_group_of_a_hosted_and_a_proxy_repository",
            client: "helm",
            modality: "group",
        }],
        (Terraform, Hosted) => &[ConformanceCase {
            suite: "hsp158_terraform_modules_client",
            case: "the_terraform_client_inits_a_private_module",
            client: "terraform",
            modality: "hosted",
        }],
        // The apm hosted cell is accredited with the real client: the
        // pinned `apm` 0.39.2 publishes (PUT, bearer over TLS) and
        // installs from the registry, the lockfile is reproducible under
        // `--frozen`, and the client's own errors carry every refusal the
        // registry makes (Cedar denial, foreign account, invalid package,
        // immutability, digest mismatch).
        (Apm, Hosted) => &[
            ConformanceCase {
                suite: "hsp371_apm_hosted_it",
                case: "the_real_apm_client_publishes_installs_and_reproduces_the_lockfile",
                client: "apm",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "hsp371_apm_hosted_it",
                case: "the_native_client_refuses_what_the_registry_refuses",
                client: "apm",
                modality: "hosted",
            },
        ],
        (Apm, Proxy) => &[
            // The proxy is accredited with the real client: the pinned
            // `apm` 0.39.2 installs a package and a versioned dependency
            // through the proxy against a second Hodei that speaks the
            // same dialect, and installs them again with the client cache
            // empty and the upstream gone.
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_real_apm_client_installs_a_versioned_dependency_through_the_proxy",
                client: "apm",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_proxy_replays_the_install_with_the_client_cache_empty_and_the_upstream_gone",
                client: "apm",
                modality: "proxy",
            },
            // The refusals of the proxy are proven in the same suite:
            // the path that is out of scope is not asked upstream, and the
            // credential of the client never travels to the upstream.
            // They are protocol cases: they drive the wire with the real
            // `curl`, not with the native client.
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_proxy_refuses_the_paths_outside_its_scopes_and_never_asks_the_upstream",
                client: "curl",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_proxy_never_sends_the_credential_of_the_client_to_the_upstream",
                client: "curl",
                modality: "proxy",
            },
            // The rule of the dialect about the cache and the promise of
            // the credential are proven in the same suite: the versions
            // document is revalidated without any cache configuration, and
            // a credential revoked after a download leaves the copy the
            // service holds in place without asking the upstream again.
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_proxy_sees_a_version_published_upstream_without_a_cache_configuration",
                client: "curl",
                modality: "proxy",
            },
            ConformanceCase {
                suite: "hsp379_apm_proxy",
                case: "the_proxy_serves_its_own_copy_when_the_credential_is_revoked_after_the_download",
                client: "curl",
                modality: "proxy",
            },
        ],
        (Apm, Group) => &[
            // The group is accredited with the real client: the pinned
            // `apm` 0.39.2 installs an internal root and a proxy
            // dependency through the group, and installs them again with
            // the client cache empty and the upstream gone.
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_real_apm_client_installs_an_internal_root_and_a_proxy_dependency_through_the_group",
                client: "apm",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_replays_the_install_with_the_client_cache_empty_and_the_upstream_gone",
                client: "apm",
                modality: "group",
            },
            // The refusals of the group are proven in the same suite: a
            // version that two members declare with other bytes is a
            // conflict and not a substitution, a package that the account
            // already published is not resolved from an upstream, a
            // namespace that the group reserves is not resolved from its
            // public members, a member that fails stops the resolution, a
            // member the principal cannot read is omitted without saying
            // it exists, and the group does not publish. They are protocol
            // cases: they drive the wire with the real `curl`, not with
            // the native client.
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_refuses_a_version_that_two_members_declare_with_other_bytes",
                client: "curl",
                modality: "group",
            },
            // The precedence itself is proven in the same suite: a version
            // that two members declare with the **same** bytes belongs to
            // the first member of the configured precedence, and the order
            // of the configuration is what decides.
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_first_member_in_the_precedence_owns_the_version",
                client: "curl",
                modality: "group",
            },
            // And a member that fails stops the resolution: the group does
            // not degrade to a document composed out of what the other
            // members hold.
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "a_member_that_fails_stops_the_composition",
                client: "curl",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_does_not_resolve_a_reserved_package_from_its_proxy_members",
                client: "curl",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_does_not_resolve_a_reserved_namespace_from_its_proxy_members",
                client: "curl",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_omits_a_member_the_principal_cannot_read",
                client: "curl",
                modality: "group",
            },
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_refuses_the_publication_of_a_package",
                client: "curl",
                modality: "group",
            },
            // The accreditation of the cell is the contract that was
            // tested: the dialect, the client and the suites are read
            // from the profile and not written beside it.
            ConformanceCase {
                suite: "hsp382_apm_group",
                case: "the_group_cell_is_accredited_for_the_dialect_that_was_proven",
                client: "curl",
                modality: "group",
            },
        ],
        (Terraform, Proxy) => &[ConformanceCase {
            suite: "hsp304_terraform_init",
            case: "the_real_terraform_inits_a_provider_through_the_https_mirror",
            client: "terraform",
            modality: "proxy",
        }],
        // Refused cells declare no case: nothing accredits what is not
        // served.
        _ => &[],
    }
}

/// The suites that prove a refusal in the dialect of the format.
///
/// A refused modality is refused by the configuration and by the surface
/// of the format when the format has one. Where the refusal has been
/// proven against the wire —a group of go answered with the dialect error
/// of go, not with a raw answer— the suite that proved it is named here,
/// and the meta-conformance client checks it like the accreditation
/// suites: it exists, and it speaks of the format and the modality it
/// refuses.
fn refusal_evidence_of(
    _format: RepositoryFormat,
    _mode: RepositoryMode,
) -> &'static [&'static str] {
    &[]
}

/// The limit or operational note a cell carries.
fn note_of(format: RepositoryFormat, mode: RepositoryMode) -> &'static str {
    match (format, mode) {
        (RepositoryFormat::Oci, RepositoryMode::Hosted) => {
            "serves OCI images, indexes, and Helm OCI charts (hsp121_helm_oci); classic Helm index repositories are not served"
        }
        (RepositoryFormat::Cargo, RepositoryMode::Group) => {
            "the group composes the sparse index across members and each version is resolved \
             from the first member in configured precedence: a version declared with other \
             bytes by two members is an explicit 409, and a name a hosted repository of the \
             account knows is never resolved from the proxy members (hsp363_cargo_group_cli)"
        }
        (RepositoryFormat::Maven2, RepositoryMode::Proxy) => {
            "protocol-verified only (hsp110_maven_remote_e2e); the real mvn resolves through the \
             group (hsp110_maven_cli), and no standalone mvn-against-proxy case is declared yet"
        }
        (RepositoryFormat::Npm, RepositoryMode::Proxy) => {
            "the real npm installs through the direct proxy and again from its cache with              the upstream blocked (hsp111_npm_cli, HSP-361); the protocol publications case              stays declared beside it, counted per case, and the group cases never accredit              this cell (HSP-593)"
        }
        (RepositoryFormat::PyPi, RepositoryMode::Proxy) => {
            "the real pip downloads a wheel through the direct proxy and again from its cache \
             with the upstream gone (hsp112_pypi_e2e); the protocol index case stays declared \
             beside it, counted per case (HSP-593)"
        }
        (RepositoryFormat::NuGet, RepositoryMode::Proxy) => {
            "the real dotnet restores through the direct proxy as the only source and a second \
             client is served from its cache (hsp120_nuget_e2e); the protocol cache case stays \
             declared beside it, counted per case (HSP-593)"
        }
        (RepositoryFormat::Go, RepositoryMode::Proxy) => {
            "the real go client downloads through the direct proxy and again from its cache \
             without upstream (hsp121_go_client); the protocol cache case stays declared \
             beside it, counted per case (HSP-593)"
        }
        (RepositoryFormat::Go, RepositoryMode::Group) => {
            "a go group resolves a version from a single member: its .info, .mod and .zip never come from two members, so the go.sum of the client describes one version"
        }
        (RepositoryFormat::NuGet, RepositoryMode::Group) => {
            "a nuget group composes versions across members and resolves each id/version from a single member in configured precedence order, never mixing metadata and bytes from different origins"
        }
        // REV-05: the RPM family carries three distinct guarantees and the
        // accreditation names each one's honest state. The repository
        // metadata signature (repomd) is verified by the real dnf5 client
        // (`repo_gpgcheck=1`) against the key the repository itself serves;
        // the package checksum is verified against the committed metadata
        // (tampered content fails closed); the per-package RPM signature is
        // NOT a Hodei guarantee — the server neither signs nor verifies
        // individual packages, the fixture packages are unsigned and the
        // fixture repo runs `gpgcheck=0`. When the client policy demands the
        // signature (`gpgcheck=1`), the real client refuses an RPM that is
        // unsigned or signed by an unauthorized key: that enforcement is the
        // client's, exercised in hsp235_rpm_proxy, and the server's only part
        // is serving the bytes faithfully so the client's check is meaningful.
        (RepositoryFormat::Rpm, RepositoryMode::Proxy) => {
            "the real dnf installs a package through the direct proxy and again offline from \
             the committed snapshot (hsp235_rpm_proxy); the protocol snapshot case stays \
             declared beside it, counted per case (HSP-593). Guarantees, \
             named apart: the repomd signature is verified by the real dnf5 client \
             (repo_gpgcheck=1) against the upstream key the proxy serves; the package checksum \
             is verified by the proxy against the committed primary (tampered content fails \
             closed); the per-package RPM signature is not a Hodei guarantee (the fixture runs \
             gpgcheck=0), and with gpgcheck=1 the real client refuses an unsigned or \
             unauthorized-signed package (hsp235_rpm_proxy)"
        }
        (RepositoryFormat::Rpm, RepositoryMode::Hosted) => {
            "the real dnf5 client verifies the signed repository metadata (repo_gpgcheck=1 \
             against the hub key /key.asc serves, hsp122_yum_client); the primary the server \
             derives declares every published package's checksum; the per-package RPM \
             signature is not a Hodei guarantee: the server neither signs nor verifies \
             individual packages and the client's gpgcheck policy governs it (the fixture \
             runs gpgcheck=0)"
        }
        (RepositoryFormat::Rpm, RepositoryMode::Group) => {
            "the real dnf5 client installs hosted and proxy packages through the group and \
             verifies the Hodei-signed repository metadata (repo_gpgcheck=1, \
             hsp236_rpm_group); the per-package RPM signature is not a Hodei guarantee and \
             the fixture runs gpgcheck=0"
        }
        (RepositoryFormat::Apt, RepositoryMode::Proxy) => {
            "the real apt-get installs through the direct proxy and again offline from its \
             cache (hsp195_apt_dgraph_it); the protocol precedence case over a real graph stays \
             declared beside it, counted per case (HSP-593)"
        }
        (RepositoryFormat::Apt, RepositoryMode::Group) => {
            "the real apt-get installs hosted and proxy packages through the group under the \
             Hodei signature (hsp195_apt_dgraph_it); the group snapshot coherence case stays \
             declared beside it as protocol evidence (real gpgv), counted per case (HSP-593)"
        }
        (RepositoryFormat::Terraform, RepositoryMode::Hosted) => {
            "private module registry (terraform-module-registry), not a provider origin registry"
        }
        (RepositoryFormat::Terraform, RepositoryMode::Proxy) => {
            "provider network mirror (terraform-provider-network-mirror), not a provider origin registry; archive URLs require [signing] keys in the deployment"
        }
        (RepositoryFormat::Terraform, RepositoryMode::Group) => {
            "terraform has no group modality: modules are hosted and providers are mirrored via proxy"
        }
        (RepositoryFormat::Conan, RepositoryMode::Proxy) => {
            "conan proxy of a Conan 2 remote: the client resolves a recipe revision, a \
             package id and a package revision that the upstream declares, and the bytes \
             served are the upstream's; it does not publish and it does not run recipes"
        }
        (RepositoryFormat::Conan, RepositoryMode::Group) => {
            "conan group of the members of the account: the member that declares a recipe \
             revision owns it, with its package ids and its package revisions, so a recipe \
             revision and a package revision never come from two members; a revision that \
             two members declare with different files is an explicit 409, a reference a \
             hosted repository of the account holds is never resolved from the proxy \
             members, and the group never publishes (hsp375_conan_group)"
        }
        (RepositoryFormat::Galaxy, RepositoryMode::Hosted) => {
            "galaxy hosted of the collections API v3: the client publishes and installs \
             collections; the legacy roles API is not served"
        }
        (RepositoryFormat::Galaxy, RepositoryMode::Proxy) => {
            "galaxy proxy of the collections API v3 of a Galaxy server: the client resolves a \
             collection version that the upstream declares and the bytes served are the \
             upstream's, checked against the sha256 it declared; the signed redirections are \
             followed here and the client never sees them; it does not publish, and the legacy \
             roles API is not served"
        }
        (RepositoryFormat::Galaxy, RepositoryMode::Group) => {
            "galaxy group of the members of the account: the member that declares a collection \
             version owns it, with its artifact, its digest and its signatures, so a version \
             never comes from two members; a version that two members declare with a different \
             identity is an explicit 409 in its version document and in its artifact, a \
             collection a hosted repository of the account holds is never resolved from the \
             proxy members, a member that fails stops the resolution, a listing that cannot be \
             read whole is not served, and the group never publishes (hsp376_galaxy_group)"
        }
        (RepositoryFormat::Hf, RepositoryMode::Hosted) => {
            "hf hosted of models: the client publishes the model with `hf upload` (the creation of the repository, the preupload, the batch of LFS, the bytes on a signed URL and the commit) and resolves it with `hf download`; the commit is a name of 40 hexadecimal characters that does not move, and the revision is visible only when its objects are complete; the content the operator seeds is read by the same dialect; the xet transfer is not served, and the publication needs a signing key (hsp369_hf_hosted_client)"
        }
        (RepositoryFormat::Hf, RepositoryMode::Proxy) => {
            "hf proxy of models: the client resolves a model against the upstream hub the repository declares and the bytes served are the upstream's, checked against the sha256 it declares; the revision that moves is pinned to the commit it resolves to; the redirections of the upstream are followed here and the client never sees them; only models are served, and datasets, spaces, inference and the xet protocol are not"
        }
        (RepositoryFormat::Hf, RepositoryMode::Group) => {
            "hf has no group modality: the composition of a resolution across members is not proven with the real client"
        }
        (RepositoryFormat::Helm, RepositoryMode::Hosted) => {
            "classic chart repository: the index.yaml is derived from the committed assets and the charts are published through Hodei's API (there is no classic helm push); Helm OCI rides the oci surface"
        }
        (RepositoryFormat::Helm, RepositoryMode::Proxy) => {
            "classic chart repository proxy: mirrors upstream index.yaml with allowlisted/SSRF-checked URLs, verifies chart digests and .prov byte-for-byte, refuses publication, and serves offline cache; hosted classic also exists on /helm/ and Helm OCI rides the oci surface"
        }
        (RepositoryFormat::Helm, RepositoryMode::Group) => {
            "classic chart repository group: the index.yaml is composed from the hosted and proxy members, each chart version is owned by one member, a name the account holds hosted is never served from an upstream, a version two members offer with different bytes is a conflict, and the group never publishes"
        }
        (RepositoryFormat::Apm, RepositoryMode::Hosted) => {
            "experimental format: APM Registry HTTP API v1 hosted skills distribution; protocol and client behavior may evolve before GA"
        }
        (RepositoryFormat::Apm, RepositoryMode::Proxy) => {
            "experimental format: apm proxy resolves the versions document and the package archive against the upstream registry the repository declares, keeps the digest and the origin of what it downloaded, answers from its own cache when the upstream is gone and never publishes; the client is the pinned apm 0.39.2 and the upstream proven is a second Hodei speaking the same APM Registry HTTP API v1, not a public marketplace"
        }
        (RepositoryFormat::Apm, RepositoryMode::Group) => {
            "experimental format: apm group composes the versions its members declare, each version is owned by the first member in the configured precedence and is served by it with its digest and its origin, a package the account already holds hosted is never resolved from an upstream, a namespace the group reserves is never resolved from its public members, a version two members declare with other bytes is a conflict and not a substitution, a member the principal cannot read is omitted without saying it exists, a member that fails stops the resolution, and the group never publishes; the client is the pinned apm 0.39.2 and the upstream proven is a second Hodei speaking the same APM Registry HTTP API v1, not a public marketplace"
        }
        _ => "",
    }
}

/// The cell the registry declares for a format in a modality.
///
/// The status is derived, not written by hand: a cell with at least one
/// concrete case driving a native client of the format is
/// [`Accreditation::NativeClient`], a cell whose cases only exercise the
/// wire is [`Accreditation::ProtocolOnly`], and a cell with no suites is
/// [`Accreditation::NotSupported`]. Deriving it keeps one truth and lets
/// [`audit`] enforce coherence on any declaration it is handed.
pub fn cell(format: RepositoryFormat, mode: RepositoryMode) -> ConformanceCell {
    let declarable = format.supports(&mode);
    let served = declarable;
    let evidence = evidence_of(format, mode);
    let cases = cases_of(format, mode);
    let has_native_case = cases.iter().any(|case| case.is_native_for(format));
    let status = if evidence.is_empty() {
        Accreditation::NotSupported
    } else if has_native_case {
        Accreditation::NativeClient
    } else {
        Accreditation::ProtocolOnly
    };
    ConformanceCell {
        format,
        mode,
        dialect: format.dialect_for(mode),
        declarable,
        served,
        status,
        evidence,
        cases,
        refusal_evidence: refusal_evidence_of(format, mode),
        note: note_of(format, mode),
    }
}

/// Every cell of the matrix: each declared format in each modality.
pub fn matrix() -> Vec<ConformanceCell> {
    RepositoryFormat::declared()
        .iter()
        .flat_map(|format| {
            RepositoryMode::all()
                .iter()
                .map(move |mode| cell(*format, *mode))
        })
        .collect()
}

/// How many declared cases a matrix holds, split per case between the
/// ones that drive a native client and the ones that only exercise the
/// wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaseCounts {
    /// Every declared case, native and protocol together.
    pub total: usize,
    /// Cases driving a real native client of their cell's format.
    pub native: usize,
    /// Cases exercising only the wire.
    pub protocol: usize,
}

/// What can fail when a matrix is counted per case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountFailure {
    /// The same concrete case is declared more than once: one case, one
    /// cell. Counting it twice would inflate the totals the count exists
    /// to keep honest, so the count refuses instead (HSP-593).
    DuplicatedCase {
        /// The reference declared more than once.
        reference: String,
    },
}

impl std::fmt::Display for CountFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CountFailure::DuplicatedCase { reference } => write!(
                f,
                "the case `{reference}` is declared more than once: one case, one cell, and a duplicated case is never counted twice"
            ),
        }
    }
}

impl std::error::Error for CountFailure {}

/// Count the declared cases of `cells`, per case, by the native-client
/// predicate the registry already uses ([`ConformanceCase::is_native_for`]).
///
/// A cell's accreditation status is a cell-level fact ("at least one
/// native case"): counting whole cells as native inflates the native
/// total whenever a cell mixes native and protocol cases. This count
/// never does that: each case is classified on its own client's merits,
/// and a case declared twice is an explicit error
/// ([`CountFailure::DuplicatedCase`]), never a double count — the same
/// rule [`audit`] enforces as [`AuditFailure::CaseReused`], at counting
/// time (HSP-593).
pub fn count_cases(cells: &[ConformanceCell]) -> Result<CaseCounts, CountFailure> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut counts = CaseCounts {
        total: 0,
        native: 0,
        protocol: 0,
    };
    for cell in cells {
        for case in cell.cases {
            let reference = case.reference();
            if !seen.insert(reference.clone()) {
                return Err(CountFailure::DuplicatedCase { reference });
            }
            counts.total += 1;
            if case.is_native_for(cell.format) {
                counts.native += 1;
            } else {
                counts.protocol += 1;
            }
        }
    }
    Ok(counts)
}

/// The modality pairs this release serves, derived from the registry.
///
/// The capabilities endpoint and the meta-conformance client both start
/// here: what is served is what the registry says, and nothing else.
pub fn served_pairs() -> Vec<(RepositoryFormat, RepositoryMode)> {
    RepositoryFormat::served()
        .iter()
        .flat_map(|format| {
            format
                .serves_modes()
                .iter()
                .map(move |mode| (*format, *mode))
        })
        .collect()
}

/// What can fail when a declared matrix is audited.
///
/// The failure names the cell and the rule it broke: an explanation the
/// client can answer with, and not a bare refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditFailure {
    /// The matrix does not cover every declared format in every modality,
    /// or it covers one twice, or it names a format that is not declared.
    Coverage {
        /// What is wrong about the coverage.
        detail: String,
    },
    /// A cell points at a name that is not a suite of this workspace.
    UnknownEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
        /// The name that is not a suite.
        stem: String,
    },
    /// A cell is accredited for a modality the declared service does not
    /// serve: an accreditation of something that does not exist.
    AccreditedButNotServed {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
    },
    /// A cell is accredited and names no suite: an accreditation without
    /// proof.
    AccreditedWithoutEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
    },
    /// A cell claims native client accreditation without naming a single
    /// native client suite.
    NativeClientWithoutClientEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
    },
    /// A cell names a native client suite that is not listed in its evidence.
    UnknownNativeClientEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
        /// The suite stem missing from `evidence`.
        stem: String,
    },
    /// A protocol-only cell carries native client suites: its status does not
    /// match its evidence.
    ProtocolOnlyWithNativeClientEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
    },
    /// A cell declares a concrete case whose suite is not among the cell's
    /// evidence.
    UnknownCaseSuite {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
        /// The reference of the misplaced case.
        case: String,
    },
    /// A cell declares a concrete case whose modality is not the cell's: a
    /// case of one modality can never accredit another.
    CaseOfAnotherModality {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
        /// The reference of the case and the modality it declares.
        case: String,
    },
    /// The same concrete case is declared for two cells: one case, one
    /// cell. A suite reused across modalities proves neither.
    CaseReused {
        /// What was reused, and where.
        detail: String,
    },
    /// A cell's `declarable` or `served` flags disagree with the declared
    /// service or its accreditation status.
    StateMismatch {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
        /// What disagreed.
        detail: &'static str,
    },
    /// A refused cell carries accreditation suites: a refusal that
    /// pretends to be served.
    NotSupportedWithEvidence {
        /// The format of the cell.
        format: &'static str,
        /// The modality of the cell.
        mode: &'static str,
    },
    /// The declared service serves a modality that no suite accredits: a
    /// promise without proof.
    ServedWithoutAccreditation {
        /// The format of the pair.
        format: &'static str,
        /// The modality of the pair.
        mode: &'static str,
    },
}

impl std::fmt::Display for AuditFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuditFailure::Coverage { detail } => write!(
                f,
                "the matrix does not cover the declared formats and modalities: {detail}"
            ),
            AuditFailure::UnknownEvidence { format, mode, stem } => {
                write!(
                    f,
                    "the cell {format}/{mode} names `{stem}`, which is not a suite of this workspace"
                )
            }
            AuditFailure::AccreditedButNotServed { format, mode } => {
                write!(
                    f,
                    "the cell {format}/{mode} is accredited for a modality the release does not serve: an accreditation of something that does not exist"
                )
            }
            AuditFailure::AccreditedWithoutEvidence { format, mode } => {
                write!(
                    f,
                    "the cell {format}/{mode} is accredited without a single suite: an accreditation without proof"
                )
            }
            AuditFailure::NativeClientWithoutClientEvidence { format, mode } => {
                write!(
                    f,
                    "the cell {format}/{mode} claims native client accreditation without a single native client suite"
                )
            }
            AuditFailure::UnknownNativeClientEvidence { format, mode, stem } => {
                write!(
                    f,
                    "the cell {format}/{mode} names native client suite `{stem}` that is not listed in its evidence"
                )
            }
            AuditFailure::ProtocolOnlyWithNativeClientEvidence { format, mode } => {
                write!(
                    f,
                    "the cell {format}/{mode} is marked protocol-only while carrying native client suites"
                )
            }
            AuditFailure::UnknownCaseSuite { format, mode, case } => {
                write!(
                    f,
                    "the cell {format}/{mode} declares the case `{case}`, whose suite is not among the cell's evidence"
                )
            }
            AuditFailure::CaseOfAnotherModality { format, mode, case } => {
                write!(
                    f,
                    "the cell {format}/{mode} declares the case `{case}`, which names another modality: a case of one modality cannot accredit another"
                )
            }
            AuditFailure::CaseReused { detail } => {
                write!(
                    f,
                    "the same concrete case is declared for two cells: {detail}"
                )
            }
            AuditFailure::StateMismatch {
                format,
                mode,
                detail,
            } => {
                write!(
                    f,
                    "the cell {format}/{mode} has inconsistent declarable/served flags: {detail}"
                )
            }
            AuditFailure::NotSupportedWithEvidence { format, mode } => {
                write!(
                    f,
                    "the cell {format}/{mode} is refused and still names accreditation suites: a refusal that pretends to be served"
                )
            }
            AuditFailure::ServedWithoutAccreditation { format, mode } => {
                write!(
                    f,
                    "the release serves {format}/{mode} and no suite accredits it: a promise without proof"
                )
            }
        }
    }
}

/// Whether a name can be a suite of this workspace.
///
/// The suites are the integration test targets, named by file stem: lower
/// case letters, digits and underscores, long enough to be a name and
/// short enough to be one. The existence of the file is the client's
/// check; this is only the shape a name must have to be one at all.
fn plausible_suite(stem: &str) -> bool {
    (4..=64).contains(&stem.len())
        && stem.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
        && stem
            .chars()
            .any(|character| character.is_ascii_alphabetic())
}

/// Whether a name can be the test function of a case.
///
/// The same alphabet as a suite stem, and long enough to be a sentence in
/// the language of the tests, which is exactly what the names of this
/// workspace are.
fn plausible_case_name(case: &str) -> bool {
    (4..=96).contains(&case.len())
        && case.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
        && case
            .chars()
            .any(|character| character.is_ascii_alphabetic())
}

/// The audit of a declared matrix against a declared service.
///
/// `matrix` is the cells a client was handed, `declared` the formats the
/// registry declares, and `served` the modality pairs the release claims
/// to serve. The audit demands coherence between the three: everything
/// declared is covered once, an accreditation is always backed by suites
/// and always about a served modality, a served modality is always
/// accredited, and every concrete case is bound to exactly one cell of
/// its own modality. A fraudulent declaration —cargo hosted accredited by
/// the proxy suite, a group case declared for the proxy cell, cargo group
/// promised without evidence, a suite name erased— fails here with the
/// rule it broke.
pub fn audit(
    matrix: &[ConformanceCell],
    declared: &[RepositoryFormat],
    served: &[(RepositoryFormat, RepositoryMode)],
) -> Result<(), AuditFailure> {
    let modes = [
        RepositoryMode::Hosted,
        RepositoryMode::Proxy,
        RepositoryMode::Group,
    ];
    let mut expected = BTreeSet::new();
    for format in declared {
        for mode in modes {
            expected.insert((format.as_str(), mode.as_str()));
        }
    }
    let served_names: BTreeSet<(&str, &str)> = served
        .iter()
        .map(|(format, mode)| (format.as_str(), mode.as_str()))
        .collect();

    // One case, one cell: the same concrete case declared twice — across
    // modalities or across formats — proves neither cell. This walks the
    // whole matrix first, so a reuse inside an otherwise honest cell is
    // seen before anything else is judged.
    let mut case_owner: BTreeMap<String, String> = BTreeMap::new();
    for cell in matrix {
        for case in cell.cases {
            let reference = case.reference();
            if let Some(previous) = case_owner.get(&reference) {
                return Err(AuditFailure::CaseReused {
                    detail: format!(
                        "`{reference}` is declared for {previous} and again for {}/{}",
                        cell.format.as_str(),
                        cell.mode.as_str()
                    ),
                });
            }
            case_owner.insert(
                reference,
                format!("{}/{}", cell.format.as_str(), cell.mode.as_str()),
            );
        }
    }

    let mut found = BTreeSet::new();
    for cell in matrix {
        if !RepositoryFormat::declared().contains(&cell.format) {
            return Err(AuditFailure::Coverage {
                detail: format!(
                    "the cell {}/{} names a format the registry does not declare",
                    cell.format.as_str(),
                    cell.mode.as_str()
                ),
            });
        }
        let coordinates = (cell.format.as_str(), cell.mode.as_str());
        if !found.insert(coordinates) {
            return Err(AuditFailure::Coverage {
                detail: format!(
                    "the cell {}/{} is declared twice",
                    cell.format.as_str(),
                    cell.mode.as_str()
                ),
            });
        }
        let (format, mode) = coordinates;
        let is_served = served_names.contains(&coordinates);
        for case in cell.cases {
            let reference = case.reference();
            if !cell.evidence.contains(&case.suite) {
                return Err(AuditFailure::UnknownCaseSuite {
                    format,
                    mode,
                    case: reference,
                });
            }
            if case.modality != cell.mode.as_str() {
                return Err(AuditFailure::CaseOfAnotherModality {
                    format,
                    mode,
                    case: reference,
                });
            }
            if !plausible_suite(case.suite) || !plausible_case_name(case.case) {
                return Err(AuditFailure::UnknownEvidence {
                    format,
                    mode,
                    stem: reference,
                });
            }
        }
        match cell.status {
            Accreditation::NativeClient | Accreditation::ProtocolOnly => {
                if !is_served {
                    return Err(AuditFailure::AccreditedButNotServed { format, mode });
                }
                if !cell.declarable || !cell.served {
                    return Err(AuditFailure::StateMismatch {
                        format,
                        mode,
                        detail: "an accredited or protocol-verified cell must be declarable and served",
                    });
                }
                if cell.evidence.is_empty() {
                    return Err(AuditFailure::AccreditedWithoutEvidence { format, mode });
                }
                for stem in cell.suites() {
                    if !plausible_suite(stem) {
                        return Err(AuditFailure::UnknownEvidence {
                            format,
                            mode,
                            stem: stem.to_string(),
                        });
                    }
                }
                if cell.status == Accreditation::NativeClient {
                    if cell.native_client_evidence().is_empty() {
                        return Err(AuditFailure::NativeClientWithoutClientEvidence {
                            format,
                            mode,
                        });
                    }
                    for stem in cell.native_client_evidence() {
                        if !plausible_suite(stem) {
                            return Err(AuditFailure::UnknownEvidence {
                                format,
                                mode,
                                stem: stem.to_string(),
                            });
                        }
                        if !cell.evidence.contains(&stem) {
                            return Err(AuditFailure::UnknownNativeClientEvidence {
                                format,
                                mode,
                                stem: stem.to_string(),
                            });
                        }
                    }
                } else if !cell.native_client_cases().next().is_none() {
                    return Err(AuditFailure::ProtocolOnlyWithNativeClientEvidence {
                        format,
                        mode,
                    });
                }
            }
            Accreditation::NotSupported => {
                if is_served && cell.evidence.is_empty() {
                    return Err(AuditFailure::ServedWithoutAccreditation { format, mode });
                }
                if cell.declarable || cell.served {
                    return Err(AuditFailure::StateMismatch {
                        format,
                        mode,
                        detail: "an unsupported cell cannot be marked declarable or served",
                    });
                }
                if !cell.evidence.is_empty() || !cell.cases.is_empty() {
                    return Err(AuditFailure::NotSupportedWithEvidence { format, mode });
                }
                for stem in cell.suites() {
                    if !plausible_suite(stem) {
                        return Err(AuditFailure::UnknownEvidence {
                            format,
                            mode,
                            stem: stem.to_string(),
                        });
                    }
                }
            }
        }
    }
    if let Some(missing) = expected.difference(&found).next() {
        return Err(AuditFailure::Coverage {
            detail: format!(
                "the cell {}/{} is missing from the matrix",
                missing.0, missing.1
            ),
        });
    }
    for (format, mode) in served {
        let accredited = matrix
            .iter()
            .any(|cell| cell.format == *format && cell.mode == *mode && cell.status.is_served());
        if !accredited {
            return Err(AuditFailure::ServedWithoutAccreditation {
                format: format.as_str(),
                mode: mode.as_str(),
            });
        }
    }
    Ok(())
}

/// The names a suite must speak of, for the format of the cell.
///
/// The first alias is the name on the wire; the others are the names the
/// suites and the clients use. A suite that accredits a format names it:
/// that is the rule a fraudulent declaration cannot pass, because the
/// generic proxy suite does not speak of cargo and the cargo suite does
/// not speak of nuget.
fn aliases_of(format: RepositoryFormat) -> &'static [&'static str] {
    match format {
        RepositoryFormat::Raw => &["raw"],
        RepositoryFormat::Oci => &["oci"],
        RepositoryFormat::Maven2 => &["maven2", "maven"],
        RepositoryFormat::Npm => &["npm"],
        RepositoryFormat::PyPi => &["pypi"],
        RepositoryFormat::Cargo => &["cargo"],
        RepositoryFormat::NuGet => &["nuget"],
        RepositoryFormat::Go => &["go"],
        RepositoryFormat::Helm => &["helm"],
        RepositoryFormat::Apt => &["apt"],
        RepositoryFormat::Rpm => &["rpm", "yum", "dnf"],
        RepositoryFormat::Terraform => &["terraform", "tofu", "opentofu"],
        RepositoryFormat::Conan => &["conan"],
        RepositoryFormat::Galaxy => &["galaxy", "ansible"],
        RepositoryFormat::Hf => &["hf", "huggingface"],
        RepositoryFormat::Apm => &["apm"],
    }
}

/// The words a suite must speak of, for a composed modality.
///
/// The hosted modality is the write surface every publish exercise runs
/// on, and asking every suite for the word would be a rule about prose
/// and not about proof. The proxy and the group are composed modalities:
/// a suite that accredits one names it — in singular or plural, in
/// English or in Spanish — because resolution against an upstream or
/// across members is machinery the file exercises on purpose.
fn mode_words_of(mode: RepositoryMode) -> &'static [&'static str] {
    match mode {
        RepositoryMode::Proxy => &["proxy", "proxies"],
        RepositoryMode::Group => &["group", "groups", "grupo", "grupos"],
        RepositoryMode::Hosted => &[],
    }
}

/// What can fail when the content of a suite is matched against a cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceMismatch {
    /// Why the suite does not speak of the cell.
    pub detail: String,
}

impl std::fmt::Display for EvidenceMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

/// Native CLI client tool names expected in a suite claiming
/// [`Accreditation::NativeClient`] for a format.
fn native_client_tools_of(format: RepositoryFormat) -> &'static [&'static str] {
    match format {
        RepositoryFormat::Raw => &["curl"],
        RepositoryFormat::Oci => &["skopeo", "oras", "podman", "docker", "helm"],
        RepositoryFormat::Maven2 => &["mvn"],
        RepositoryFormat::Npm => &["npm"],
        RepositoryFormat::PyPi => &["pip", "twine"],
        RepositoryFormat::Cargo => &["cargo"],
        RepositoryFormat::NuGet => &["dotnet"],
        RepositoryFormat::Go => &["go"],
        RepositoryFormat::Helm => &["helm"],
        RepositoryFormat::Apt => &["apt", "podman"],
        RepositoryFormat::Rpm => &["dnf", "yum", "podman"],
        RepositoryFormat::Terraform => &["terraform", "tofu"],
        RepositoryFormat::Conan => &["conan"],
        RepositoryFormat::Galaxy => &["ansible"],
        RepositoryFormat::Hf => &["hf", "huggingface"],
        RepositoryFormat::Apm => &["apm"],
    }
}

/// Whether `content` is the text of a suite that the cell declares and
/// that speaks of the format and the modality of the cell.
///
/// The words are matched whole and without case: a mention of cargo
/// inside a longer word is not a mention of cargo, and the match is the
/// one a reader makes, not the one a substring makes. This is the check
/// that a fraudulent declaration cannot pass: an accreditation of cargo
/// hosted by the generic proxy suite carries the right shape and the
/// right names, and the suite still does not say cargo.
pub fn accredits(
    cell: &ConformanceCell,
    stem: &str,
    content: &str,
) -> Result<(), EvidenceMismatch> {
    if !cell.status.is_served() {
        return Err(EvidenceMismatch {
            detail: format!(
                "the cell {}/{} is refused: nothing accredits what is not served",
                cell.format.as_str(),
                cell.mode.as_str()
            ),
        });
    }
    names_the_cell(cell, stem, content, cell.evidence)
}

/// Whether `content` is the text of a suite that proves the refusal the
/// cell declares.
pub fn refuses(cell: &ConformanceCell, stem: &str, content: &str) -> Result<(), EvidenceMismatch> {
    if cell.status != Accreditation::NotSupported {
        return Err(EvidenceMismatch {
            detail: format!(
                "the cell {}/{} is served: nothing is refused to prove",
                cell.format.as_str(),
                cell.mode.as_str()
            ),
        });
    }
    names_the_cell(cell, stem, content, cell.refusal_evidence)
}

fn names_the_cell(
    cell: &ConformanceCell,
    stem: &str,
    content: &str,
    declared: &[&str],
) -> Result<(), EvidenceMismatch> {
    let (format, mode) = (cell.format.as_str(), cell.mode.as_str());
    if !declared.contains(&stem) {
        return Err(EvidenceMismatch {
            detail: format!("the suite `{stem}` is not one the cell {format}/{mode} declares"),
        });
    }
    let words = words_of(content);
    let aliases = aliases_of(cell.format);
    if !aliases.iter().any(|alias| words.contains(*alias)) {
        return Err(EvidenceMismatch {
            detail: format!(
                "the suite `{stem}` does not name the format {format}: it cannot accredit it"
            ),
        });
    }
    let mode_words = mode_words_of(cell.mode);
    if !mode_words.is_empty() && !mode_words.iter().any(|word| words.contains(*word)) {
        return Err(EvidenceMismatch {
            detail: format!(
                "the suite `{stem}` does not name the modality {mode}: it cannot accredit it"
            ),
        });
    }
    Ok(())
}

/// The body of the test function named `case`, when `content` holds it as
/// a real test.
///
/// A real case is a `fn case(` (plain or `async fn`) whose attribute —
/// `#[test]` or `#[tokio::test]` — sits between it and the previous
/// closing brace, so nothing that belongs to another function can pass
/// for it. A mention of `fn case(` inside prose, a doc comment, or a file
/// name is not a case, and neither is a helper that only shares the name:
/// the attribute is what separates a test from a word.
fn the_case_body<'a>(content: &'a str, case: &str) -> Option<&'a str> {
    let marker = format!("fn {case}(");
    let mut search_from = 0;
    while let Some(found) = content[search_from..].find(&marker) {
        let start = search_from + found;
        let head = &content[..start];
        let after_last_brace = head.rfind('}').map(|position| position + 1).unwrap_or(0);
        let belongs_to_this_fn = |attribute: &str| {
            head.rfind(attribute)
                .is_some_and(|attribute_at| attribute_at >= after_last_brace)
        };
        if belongs_to_this_fn("#[test]") || belongs_to_this_fn("#[tokio::test") {
            let open = content[start..].find('{')? + start;
            let close = matching_brace(content, open)?;
            return Some(&content[open..=close]);
        }
        search_from = start + marker.len();
    }
    None
}

/// The position of the `}` that closes the `{` at `open`, counted by hand:
/// the suites are plain Rust, and a counter is all the parser they need.
fn matching_brace(content: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, character) in content[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The quoted string literal that starts at `chars[0]`, whole: a `\\`
/// hides the next character, and the literal ends at the first `"` the
/// escapes do not hide. A literal that never closes ends where the text
/// does.
fn quoted_literal_len(chars: &[char]) -> usize {
    let mut index = 1;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            '"' => return index + 1,
            _ => index += 1,
        }
    }
    chars.len()
}

/// The raw string literal that starts at `chars[0]` (`r"..."`, `r#"..."#`,
/// `r##"..."##`), whole: it ends at the `"` followed by as many `#` as it
/// opened with. A malformed opening is one character, the `r`.
fn raw_literal_len(chars: &[char]) -> usize {
    let hashes = chars[1..]
        .iter()
        .take_while(|character| **character == '#')
        .count();
    if chars.get(1 + hashes) != Some(&'"') {
        return 1;
    }
    let mut closer = vec!['"'];
    closer.resize(1 + hashes, '#');
    let mut index = 2 + hashes;
    while index <= chars.len() {
        if chars[index..].starts_with(&closer[..]) {
            return index + closer.len();
        }
        index += 1;
    }
    chars.len()
}

/// The length of the character literal that starts at `chars[0]`, when it
/// is one: `'a'`, `'\\n'`, `'\\u{7f}'`. A lifetime (`'static`) is not a
/// literal, and says so with `None`.
fn char_literal_len(chars: &[char]) -> Option<usize> {
    if chars.get(1) == Some(&'\\') {
        let mut index = 2;
        while index < chars.len() {
            if chars[index] == '\'' {
                return Some(index + 1);
            }
            index += 1;
        }
        return None;
    }
    if chars.get(2) == Some(&'\'') {
        return Some(3);
    }
    None
}

/// The text with its comments taken out — the line ones (`// ...`) and the
/// block ones (`/* ... */`, nested as far as Rust allows them) — with the
/// string, byte-string, raw-string and character literals respected: a
/// `//` inside `"..."` or `r#"..."#` is the text of a URL, not the start
/// of a remark.
///
/// What is left is what runs. A body that only speaks of its client
/// inside a comment speaks of nothing: comments are what the author set
/// aside from the code, and the code is the only thing that executes.
fn without_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    let mut block_depth = 0usize;
    while index < chars.len() {
        let character = chars[index];
        let rest = &chars[index..];
        if block_depth > 0 {
            if rest.starts_with(&['/', '*']) {
                block_depth += 1;
                index += 2;
            } else if rest.starts_with(&['*', '/']) {
                block_depth -= 1;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if rest.starts_with(&['/', '/']) {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if rest.starts_with(&['/', '*']) {
            block_depth = 1;
            index += 2;
            continue;
        }
        if character == '"' {
            let length = quoted_literal_len(rest);
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        if character == 'r' && matches!(chars.get(index + 1), Some('"') | Some('#')) {
            let length = raw_literal_len(rest);
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        if character == 'b' && chars.get(index + 1) == Some(&'"') {
            let length = 1 + quoted_literal_len(&chars[index + 1..]);
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        if character == 'b' && chars.get(index + 1) == Some(&'r') {
            let length = 1 + raw_literal_len(&chars[index + 1..]);
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        if character == '\''
            && let Some(length) = char_literal_len(rest)
        {
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        out.push(character);
        index += 1;
    }
    out
}

/// The body of a function of the file named `name`, when there is one.
///
/// The cases drive their clients through helpers — a `container_run`, a
/// client struct's `run`, a `require_*` gate — and the invocation lives in
/// the helper, not in the case. One level of this walk is what separates
/// a case that drives a client from a case that only talks about one.
fn the_fn_body<'a>(content: &'a str, name: &str) -> Option<&'a str> {
    for opening in [format!("fn {name}("), format!("fn {name}<")] {
        if let Some(found) = content.find(&opening) {
            let open = content[found..].find('{')? + found;
            let close = matching_brace(content, open)?;
            return Some(&content[open..=close]);
        }
    }
    None
}

/// The names a body calls, free functions and methods together: the words
/// immediately followed by an opening parenthesis, minus the words of the
/// language and the macros that carry their own punctuation.
fn called_names(body: &str) -> impl Iterator<Item = &str> {
    const NOT_CALLS: [&str; 12] = [
        "if", "for", "while", "match", "loop", "when", "unsafe", "fn", "struct", "impl", "mod",
        "async",
    ];
    let bytes = body.as_bytes();
    let mut names = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'(' {
            let mut end = index;
            while end > 0 && !bytes[end - 1].is_ascii_alphanumeric() && bytes[end - 1] != b'_' {
                end -= 1;
            }
            let mut start = end;
            while start > 0
                && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
            {
                start -= 1;
            }
            if end > start {
                let name = &body[start..end];
                if !NOT_CALLS.contains(&name) {
                    names.push(name);
                }
            }
        }
        index += 1;
    }
    names.into_iter()
}

/// The text of the case and of the helpers it calls, up to two levels of
/// calls (`container_run`, a client struct's `run`, a `require_*` gate,
/// and what those call in turn), with a bounded walk so a chain of
/// helpers cannot pull the whole file in.
///
/// Both inputs are already comment-free: the names the body calls and the
/// helpers the file holds are read out of [`without_comments`] text, so a
/// `fn run(` written inside a remark never resolves to a helper, and a
/// remark can never name a call.
fn the_case_and_its_helpers<'a>(body: &'a str, content: &'a str) -> Vec<&'a str> {
    let mut texts = vec![body];
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < texts.len() && texts.len() < 24 {
        for name in called_names(texts[index]) {
            if name.len() < 3 || !seen.insert(name.to_string()) {
                continue;
            }
            if let Some(helper) = the_fn_body(content, name)
                && !texts.contains(&helper)
            {
                texts.push(helper);
            }
        }
        index += 1;
    }
    texts
}

/// Whether the case drives its declared client, in its body or in the
/// helpers it calls.
///
/// The invocation is `Command::new` — or `Curl::` for the `curl` client —
/// somewhere in that chain. A case whose body and helpers never spawn the
/// client process is protocol evidence, whatever the words around it say.
fn invokes_the_client(texts: &[&str], client: &str) -> Result<(), EvidenceMismatch> {
    let spawns =
        |text: &str| text.contains("Command::new") || (client == "curl" && text.contains("Curl::"));
    if texts.iter().copied().any(spawns) {
        return Ok(());
    }
    Err(EvidenceMismatch {
        detail: format!(
            "the case drives no client process (`Command::new`{}) in its body or in the helpers it calls: \
             it is protocol evidence, not the client `{client}`",
            if client == "curl" { " or `Curl::`" } else { "" }
        ),
    })
}

/// Whether the case names the client it declares, in its body or in the
/// helpers it calls: the client binary appears as a word where the process
/// is chosen or the command line is built (`Command::new("npm")`, a
/// `require_*` gate that greps `mvn --version`, a command line with
/// `apt-get` in it).
fn names_the_client(texts: &[&str], client: &str) -> Result<(), EvidenceMismatch> {
    if texts.iter().any(|text| words_of(text).contains(client)) {
        return Ok(());
    }
    Err(EvidenceMismatch {
        detail: format!(
            "the case does not name the client `{client}` in its body or in the helpers it calls"
        ),
    })
}

/// Whether `content` is the text of a suite in which the concrete case the
/// cell declares is a real test that exercises the cell.
///
/// The check reads the suite on disk and demands, in order:
///
/// 1. the case is declared for this cell, of this cell's modality, out of
///    one of the cell's suites — the binding of a case to a cell is data
///    the [`audit`] enforces, and one case accredits exactly one cell;
/// 2. the file holds a real `#[test]`/`#[tokio::test]` function with the
///    case's name (a mention in prose, a file name, or a helper sharing
///    the name is not a case);
/// 3. the file speaks of the format — and of the modality, when it is a
///    composed one;
/// 4. when the case declares a native client, the body — or the helpers
///    it calls — spawns the client process and names the client binary,
///    all read out of the code alone: the comments (`// ...`, `/* ... */`,
///    nested) come out before anything is searched, so a client that only
///    exists in a remark is a client that does not exist. String literals
///    stay: a command line built with `format!("apt-get update")` is
///    code, and it is where the client is named.
///
/// The modality a case exercises is decided by the declaration, not by
/// the words of its body: a body that names `proxy` in a comment is not
/// a proxy exercise, and a body that resolves a proxy under a short
/// repository name proves it all the same.
pub fn verify_case(
    cell: &ConformanceCell,
    case: &ConformanceCase,
    content: &str,
) -> Result<(), EvidenceMismatch> {
    let (format, mode) = (cell.format.as_str(), cell.mode.as_str());
    if !cell.status.is_served() {
        return Err(EvidenceMismatch {
            detail: format!(
                "the cell {format}/{mode} is refused: nothing accredits what is not served"
            ),
        });
    }
    if !cell.cases.contains(case) {
        return Err(EvidenceMismatch {
            detail: format!(
                "the case `{}` is not one the cell {format}/{mode} declares",
                case.reference()
            ),
        });
    }
    if case.modality != cell.mode.as_str() {
        return Err(EvidenceMismatch {
            detail: format!(
                "the case `{}` names the modality {}, not the cell's {}: it cannot accredit it",
                case.reference(),
                case.modality,
                mode
            ),
        });
    }
    if !cell.evidence.contains(&case.suite) {
        return Err(EvidenceMismatch {
            detail: format!(
                "the case `{}` lives in `{}`, which the cell {format}/{mode} does not declare",
                case.reference(),
                case.suite
            ),
        });
    }
    names_the_cell(cell, case.suite, content, cell.evidence)?;
    let body = the_case_body(content, case.case).ok_or_else(|| EvidenceMismatch {
        detail: format!(
            "the suite `{}` holds no test function named `{}`: a mention in prose or a file name is not a case",
            case.suite, case.case
        ),
    })?;
    if case.is_native_for(cell.format) {
        // The body and its helpers are judged as code, not as text: the
        // comments come out first, so a client mentioned only inside
        // `// ...` or `/* ... */` is a client that is never invoked.
        let stripped_body = without_comments(body);
        let stripped_content = without_comments(content);
        let texts = the_case_and_its_helpers(&stripped_body, &stripped_content);
        invokes_the_client(&texts, case.client)?;
        names_the_client(&texts, case.client)?;
    }
    Ok(())
}

/// The outcome a runner observed for one case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The case ran and held.
    Pass,
    /// The case ran and did not hold.
    Fail,
    /// The case was selected but never executed: a missing binary, a
    /// skipped environment. A name in a report is not a run.
    NotRun,
}

/// What a run of one concrete case produced.
///
/// This is **observed** evidence, and it is never confused with the
/// declaration: it carries the build it ran on, the version of the client
/// that ran it, and the route it exercised. An observation proves
/// something about its build and about nothing else.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaseObservation {
    /// The suite that holds the observed case.
    pub suite: String,
    /// The test function whose run produced this observation.
    pub case: String,
    /// The outcome the runner observed.
    pub outcome: Outcome,
    /// The commit of the build that executed the case: the SHA the result
    /// belongs to, and to no other.
    pub commit: String,
    /// The version of the client binary that executed the case, when the
    /// runner recorded it (`npm 10.8.1`, `curl 8.5.0`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    /// The route the case exercised (`/npm/npm-all/left-pad`, ...), when
    /// the runner recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// The report a conformance run writes: one build, the cases it observed.
///
/// This is not a certification database and it is not required to exist:
/// a deployment that has no report simply verifies nothing, and says so.
/// When a deployment does carry one, [`verify_observation`] decides, case
/// by case, whether a recorded result belongs to the build the
/// deployment runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservationReport {
    /// The commit of the build whose run produced every observation.
    pub commit: String,
    /// One entry per observed case.
    #[serde(default)]
    pub observations: Vec<CaseObservation>,
}

/// Read an [`ObservationReport`] from its JSON text.
///
/// What can fail when a report is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportError {
    /// The text is not a report this registry can read.
    Invalid {
        /// What the reader stumbled on.
        detail: String,
    },
    /// The report carries two entries for the same case: one case, one
    /// run. A `PASS` and a `FAIL` for the same reference contradict each
    /// other, and a report that contradicts itself verifies nothing.
    DuplicatedCase {
        /// The reference observed more than once.
        reference: String,
    },
}

impl std::fmt::Display for ReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReportError::Invalid { detail } => {
                write!(f, "the observation report cannot be read: {detail}")
            }
            ReportError::DuplicatedCase { reference } => write!(
                f,
                "the observation report carries more than one result for `{reference}`: one case, one run"
            ),
        }
    }
}

impl std::error::Error for ReportError {}

/// A report that cannot be read is no report: the caller answers
/// "nothing is verified here" instead of inventing one. A report that
/// observes the same case twice is no report either: whichever entry
/// won, the other was a fact about the same case and the same build, and
/// a contradiction is never a verification.
pub fn parse_observation_report(json: &str) -> Result<ObservationReport, ReportError> {
    let report: ObservationReport =
        serde_json::from_str(json).map_err(|error| ReportError::Invalid {
            detail: error.to_string(),
        })?;
    let mut seen = BTreeSet::new();
    for observation in &report.observations {
        if !seen.insert((observation.suite.as_str(), observation.case.as_str())) {
            return Err(ReportError::DuplicatedCase {
                reference: format!("{}::{}", observation.suite, observation.case),
            });
        }
    }
    Ok(report)
}

/// The reason a report's envelope contradicts its own observations, when
/// it does.
///
/// The envelope names the build whose run produced **every** observation
/// it carries ([`ObservationReport::commit`]); an observation stamped
/// with another build is a fact the envelope never vouches for, and a
/// report that names two builds in the same breath is a report that
/// contradicts itself — like one that observes the same case twice, a
/// contradiction verifies nothing. The consumer that verifies a carried
/// report applies this **before** any verdict: a mismatch leaves every
/// observation of the report unverified, with the reason naming the two
/// builds that disagree. A coherent report answers `None`, and verifies
/// exactly as before. A report whose envelope was never compared to its
/// observations would let an envelope of one build carry the results of
/// another; this is the cross-check that closes it, without a new way
/// to fail on the surface — the verdict stays `verified`/`unverified`.
pub fn envelope_mismatch(report: &ObservationReport) -> Option<String> {
    let stranger = report
        .observations
        .iter()
        .find(|observation| observation.commit != report.commit)?;
    Some(format!(
        "the envelope of the report names build {}, but its observation of `{}::{}` belongs to \
         build {}: a report that contradicts itself verifies nothing",
        report.commit, stranger.suite, stranger.case, stranger.commit
    ))
}

/// The verdict on one declared case for one deployment build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Every fact lined up: the case ran, it held, and it ran on exactly
    /// the build this deployment serves.
    Verified {
        /// The build the verifying run belongs to (the deployment's own).
        commit: String,
        /// The reference of the case that verified.
        case: String,
        /// The client version the run recorded, when it did.
        client_version: Option<String>,
        /// The route the run recorded, when it did.
        route: Option<String>,
    },
    /// Nothing was proved for this build, and the reason says why: no
    /// result recorded, a result of another build, a `NOT_RUN`, or a
    /// failure.
    Unverified {
        /// Why nothing is verified, in words a client can act on.
        reason: String,
    },
}

impl Verification {
    /// Whether the verdict verifies anything at all.
    pub fn is_verified(&self) -> bool {
        matches!(self, Verification::Verified { .. })
    }

    /// The name of the verdict, the one that goes on the wire.
    pub fn as_str(&self) -> &'static str {
        match self {
            Verification::Verified { .. } => "verified",
            Verification::Unverified { .. } => "unverified",
        }
    }

    /// Why nothing is verified, when nothing is.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Verification::Verified { .. } => None,
            Verification::Unverified { reason } => Some(reason),
        }
    }

    /// The build the verdict belongs to, when it verifies.
    pub fn commit(&self) -> Option<&str> {
        match self {
            Verification::Verified { commit, .. } => Some(commit),
            Verification::Unverified { .. } => None,
        }
    }
}

/// Whether a recorded client version names the client the case declares,
/// and says WHICH version of it ran.
///
/// The words of the version are matched whole and without case, the way
/// [`accredits`] matches the words of a suite: `npm 10.8.1` names `npm`,
/// `Apache Maven 3.9.9` names `mvn`, and `pnpm 9.1.0` names neither. A
/// client that answers to two spellings is named by either; a tool that
/// only resembles the declared one is named by neither. Naming the tool
/// is not enough: the version has to say which version ran, so some word
/// other than the client's name has to carry a digit — the `10`, the `8`
/// and the `1` of `npm 10.8.1`. `npm unknown` — what the suite records
/// when its probe could not read a version — names the tool and no
/// version, and a receipt of no readable version is the receipt of no
/// run one can vouch for (HSP-396 F08). A version that names nothing,
/// names another tool, or names the tool without a version, is not the
/// receipt of the declared client.
pub fn client_version_is_compatible(client: &str, client_version: &str) -> bool {
    let words = words_of(client_version);
    match client {
        "mvn" => names_a_version(&words, &["mvn", "maven"]),
        "hf" => names_a_version(&words, &["hf", "huggingface"]),
        "dnf" => names_a_version(&words, &["dnf", "yum"]),
        other => names_a_version(&words, &[other]),
    }
}

/// Whether the words name one of the client's spellings AND carry a
/// version of it: a word other than any spelling, with a digit in it.
/// `unknown` is not a version: a run that cannot say what ran proves
/// nothing about what ran.
fn names_a_version(words: &BTreeSet<String>, spellings: &[&str]) -> bool {
    spellings.iter().any(|spelling| {
        words.contains(*spelling)
            && words.iter().any(|word| {
                word.chars().any(|character| character.is_ascii_digit())
                    && !spellings.contains(&word.as_str())
            })
    })
}

/// Whether the words name one of the client's spellings, with or without
/// a version: the name test of [`client_version_is_compatible`], without
/// the version demand. It is what tells `npm unknown` (the client is
/// named, the version is not) apart from `pnpm 9.1.0` (another client
/// altogether).
fn the_words_name_the_client(words: &BTreeSet<String>, spellings: &[&str]) -> bool {
    spellings.iter().any(|spelling| words.contains(*spelling))
}

/// The path prefix at which the wire mounts each format's protocol.
///
/// Every format speaks at its own address on the wire (`/npm/...`,
/// `/cargo/...`), and the route a receipt records has to live in the
/// namespace of the format the case examines: the route of a cargo run
/// never starts with `/npm/`. The prefixes here are the mounts the
/// router of the service declares (`src/router.rs`), and a contract test
/// in the root crate refuses a router that stops mounting a served
/// format at its prefix, so this vocabulary cannot drift from the wire
/// in silence. Raw and Maven2 share the `/repository/` surface — the
/// Maven dialect is served by the same handler — and OCI speaks the
/// distribution protocol at `/v2/`.
pub fn route_prefix_of(format: RepositoryFormat) -> &'static str {
    match format {
        RepositoryFormat::Raw | RepositoryFormat::Maven2 => "/repository/",
        RepositoryFormat::Oci => "/v2/",
        RepositoryFormat::Npm => "/npm/",
        RepositoryFormat::PyPi => "/pypi/",
        RepositoryFormat::Cargo => "/cargo/",
        RepositoryFormat::NuGet => "/nuget/",
        RepositoryFormat::Go => "/go/",
        RepositoryFormat::Helm => "/helm/",
        RepositoryFormat::Apt => "/apt/",
        RepositoryFormat::Rpm => "/yum/",
        RepositoryFormat::Terraform => "/terraform/",
        RepositoryFormat::Conan => "/conan/",
        RepositoryFormat::Galaxy => "/galaxy/",
        RepositoryFormat::Hf => "/hf/",
        RepositoryFormat::Apm => "/apm/",
    }
}

/// Whether the recorded route is a route of the case's format: it lives
/// in the namespace the wire mounts that format at
/// ([`route_prefix_of`]). A route of another format is the route of
/// another case — the receipt of a run that went somewhere else — and it
/// does not say where THIS case ran.
pub fn route_is_of_format(format: RepositoryFormat, route: &str) -> bool {
    route.trim().starts_with(route_prefix_of(format))
}

/// Whether the declared case is verified by the observations for the
/// build `deployment_commit`, in the cell of `format`.
///
/// The rule is strict on purpose: an empty build, a missing result, a
/// result recorded for another build, a `NOT_RUN`, a `FAIL`, and **more
/// than one result for the same reference** all verify nothing, and each
/// says which rule it failed. A `PASS` stamped with the very SHA the
/// deployment runs, and carried exactly once, is a verification — and
/// for a **native** case (one that drives a real client binary of
/// `format`) the pass must also say **who** ran and **where**: a
/// compatible `client_version` (one that names the declared client and
/// says which version ran) and a `route` of the format the case
/// examines — the route of another format is the route of another case
/// (HSP-396 F08). A pass without that identity is the declaration
/// wearing a green coat: it stays what the registry declares
/// (support), and the reason says so. A protocol case examines the wire,
/// not a client, and its pass verifies without an identity no client
/// binary exists to give it.
pub fn verify_observation(
    case: &ConformanceCase,
    observations: &[CaseObservation],
    deployment_commit: &str,
    format: RepositoryFormat,
) -> Verification {
    let reference = case.reference();
    if deployment_commit.trim().is_empty() {
        return Verification::Unverified {
            reason: "the deployment declares an empty build: no result can be attributed to it"
                .to_string(),
        };
    }
    let observed: Vec<&CaseObservation> = observations
        .iter()
        .filter(|observation| observation.suite == case.suite && observation.case == case.case)
        .collect();
    let [observation] = observed[..] else {
        return Verification::Unverified {
            reason: if observed.is_empty() {
                format!("no execution result is recorded for `{reference}` in this deployment")
            } else {
                format!(
                    "the report carries {} results for `{reference}`: one case, one run, and a \
                     contradictory report verifies nothing",
                    observed.len()
                )
            },
        };
    };
    if observation.suite != case.suite || observation.case != case.case {
        return Verification::Unverified {
            reason: format!(
                "the recorded result is for `{}::{}`, not for `{reference}`",
                observation.suite, observation.case
            ),
        };
    }
    if observation.commit != deployment_commit {
        return Verification::Unverified {
            reason: format!(
                "the result of `{reference}` belongs to build {}, not to this deployment's build {deployment_commit}",
                observation.commit
            ),
        };
    }
    match observation.outcome {
        Outcome::Pass if !case.is_native_for(format) => Verification::Verified {
            commit: observation.commit.clone(),
            case: reference,
            client_version: observation.client_version.clone(),
            route: observation.route.clone(),
        },
        Outcome::Pass => {
            // The guarantee the case examines is the declared client: the
            // receipt has to name that client, carry the version it ran
            // with, and say the route it actually exercised — a route of
            // the format the case examines, not the route of some other
            // case (HSP-396 F08).
            let version = observation
                .client_version
                .as_deref()
                .map(str::trim)
                .filter(|version| !version.is_empty());
            let route = observation
                .route
                .as_deref()
                .map(str::trim)
                .filter(|route| !route.is_empty());
            let version_ok =
                version.is_some_and(|version| client_version_is_compatible(case.client, version));
            let route_ok = route.is_some_and(|route| route_is_of_format(format, route));
            if version_ok && route_ok {
                return Verification::Verified {
                    commit: observation.commit.clone(),
                    case: reference,
                    client_version: observation.client_version.clone(),
                    route: observation.route.clone(),
                };
            }
            // The version of ANOTHER client is not the receipt of the
            // declared client; a version that names the client but no
            // version of it (`npm unknown`) is the receipt of no run one
            // can vouch for.
            if let Some(version) = version
                && !version_ok
            {
                let words = words_of(version);
                let spellings: &[&str] = match case.client {
                    "mvn" => &["mvn", "maven"],
                    "hf" => &["hf", "huggingface"],
                    "dnf" => &["dnf", "yum"],
                    other => &[other],
                };
                let what = if the_words_name_the_client(&words, spellings) {
                    "a client whose version could not be read is declared support"
                } else {
                    "a pass of another client is declared support"
                };
                return Verification::Unverified {
                    reason: format!(
                        "`{reference}` passed on build {}, but the run recorded \
                         `{version}` for the client `{}`: {what}, not observed client \
                         evidence",
                        observation.commit, case.client
                    ),
                };
            }
            // The route: absent, or the route of another format — the
            // receipt of a run that went somewhere else.
            let what = match route {
                None if version.is_none() => "no client version and no route",
                None => "no route",
                Some(route) => {
                    return Verification::Unverified {
                        reason: format!(
                            "`{reference}` passed on build {}, but the run recorded the route \
                             `{route}`, which is not a route of `{}`: the wire mounts that \
                             format at `{}`..., and a route of another format is the receipt \
                             of a run that went somewhere else — declared support, not \
                             observed client evidence",
                            observation.commit,
                            format.as_str(),
                            route_prefix_of(format)
                        ),
                    };
                }
            };
            Verification::Unverified {
                reason: format!(
                    "`{reference}` passed on build {}, but the run recorded {what}: a native \
                     pass without the identity of the client that ran it is declared \
                     support, not observed client evidence",
                    observation.commit
                ),
            }
        }
        Outcome::Fail => Verification::Unverified {
            reason: format!(
                "`{reference}` failed when it ran on build {}",
                observation.commit
            ),
        },
        Outcome::NotRun => Verification::Unverified {
            reason: format!(
                "`{reference}` was selected but never executed (NOT_RUN) on build {}",
                observation.commit
            ),
        },
    }
}

/// Counts the distinct verified cases among `observations` for the
/// build `deployment_commit`, restricted to `case`.
///
/// Answering "does this case already carry a usable receipt for this
/// build?" should not require opening every report and replaying
/// [`verify_observation`] by hand: this count is that answer in one call.
/// Each observation is offered to [`verify_observation`] on its own, so a
/// receipt only counts when it verifies alone — a `NOT_RUN`, a failure, a
/// pass of another build, or an anonymous native pass counts as nothing.
///
/// The count is of **cases**, deduplicated by case reference, never of
/// receipts (HSP-593 amendment): the same case carrying two usable
/// receipts counts once, so no caller can read `2` as two cases. For
/// the single `case` asked about the answer is therefore `1` when at
/// least one of its receipts verifies on its own and `0` otherwise.
/// The count does not say the case is accredited: that verdict stays
/// with [`verify_cell`].
pub fn count_verified_observations(
    case: &ConformanceCase,
    observations: &[CaseObservation],
    deployment_commit: &str,
    format: RepositoryFormat,
) -> usize {
    let mut verified: BTreeSet<String> = BTreeSet::new();
    for observation in observations {
        if verify_observation(
            case,
            std::slice::from_ref(observation),
            deployment_commit,
            format,
        )
        .is_verified()
        {
            verified.insert(case.reference());
        }
    }
    verified.len()
}

/// Whether the declared evidence of one cell is verified for the build
/// `deployment_commit`.
///
/// Every concrete case the cell declares must have a `PASS` recorded on
/// that exact build — and, for a native case, the identity of the client
/// that ran it ([`verify_observation`] demands a compatible client
/// version and the route exercised): one missing result, one anonymous
/// native pass is enough for the cell to be unverified, and the reason
/// names the first case that failed to line up. This is the cell-level
/// view the capabilities endpoint serves.
pub fn verify_cell(
    cell: &ConformanceCell,
    observations: &[CaseObservation],
    deployment_commit: &str,
) -> Verification {
    if !cell.status.is_served() {
        return Verification::Unverified {
            reason: format!(
                "the cell {}/{} is not served: nothing is verified for what is not served",
                cell.format.as_str(),
                cell.mode.as_str()
            ),
        };
    }
    if cell.cases.is_empty() {
        return Verification::Unverified {
            reason: format!(
                "the cell {}/{} declares no concrete case: there is nothing to verify",
                cell.format.as_str(),
                cell.mode.as_str()
            ),
        };
    }
    for case in cell.cases {
        let verdict = verify_observation(case, observations, deployment_commit, cell.format);
        if !verdict.is_verified() {
            return verdict;
        }
    }
    Verification::Verified {
        commit: deployment_commit.to_string(),
        case: cell.cases[0].reference(),
        client_version: None,
        route: None,
    }
}

/// The words of a text, lower case, whole: what a reader sees as a word.
fn words_of(content: &str) -> BTreeSet<String> {
    content
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_honest_matrix_passes_the_audit() {
        audit(&matrix(), RepositoryFormat::declared(), &served_pairs())
            .expect("the registry is coherent with itself");
    }

    /// Every served cell declares concrete cases: the verifiable
    /// references (suite, test function, client, modality) the whole
    /// profile stands on. An evidence table without cases is a list of
    /// file names, and a list of file names proves nothing.
    #[test]
    fn every_served_cell_declares_concrete_cases() {
        let mut served_cells = 0;
        for cell in matrix() {
            if !cell.status.is_served() {
                assert!(
                    cell.cases.is_empty(),
                    "the refused cell {}/{} declares cases",
                    cell.format.as_str(),
                    cell.mode.as_str()
                );
                continue;
            }
            served_cells += 1;
            assert!(
                !cell.cases.is_empty(),
                "the served cell {}/{} declares no concrete case",
                cell.format.as_str(),
                cell.mode.as_str()
            );
            for case in cell.cases {
                assert_eq!(
                    case.modality,
                    cell.mode.as_str(),
                    "the case {} names another modality than the cell it accredits",
                    case.reference()
                );
                assert!(
                    cell.evidence.contains(&case.suite),
                    "the case {} lives outside the cell's evidence",
                    case.reference()
                );
            }
            assert_eq!(
                cell.status == Accreditation::NativeClient,
                cell.native_client_cases().next().is_some(),
                "the status of {}/{} and its native cases disagree",
                cell.format.as_str(),
                cell.mode.as_str()
            );
        }
        assert!(
            served_cells >= 30,
            "the matrix serves {served_cells} cells; the matrix that was accredited served more"
        );
    }

    /// The fraud of the encargo: cargo hosted accredited by the generic
    /// proxy suite. The shape is right, the names are right, and the
    /// suite does not speak of cargo — so the client fails, and it is
    /// told why.
    #[test]
    fn a_cell_accredited_by_a_suite_that_does_not_speak_of_the_format_is_refused() {
        let matrix = matrix();
        let cargo_hosted = matrix
            .iter()
            .find(|cell| {
                cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Hosted
            })
            .expect("cargo hosted is in the matrix");
        let fraudulent = ConformanceCell {
            evidence: &["hsp106_proxy_e2e"],
            ..*cargo_hosted
        };
        let content = "//! El repository proxy remoto (HAR-12), contra el wire.\n\
                       //! El upstream es un servidor local que este fichero controla.\n";
        let failure = accredits(&fraudulent, "hsp106_proxy_e2e", content)
            .expect_err("the proxy suite does not speak of cargo");
        assert!(
            failure.detail.contains("cargo"),
            "the explanation names the format: {failure}"
        );
    }

    /// A cell accredited for a modality the release does not serve: the
    /// declaration says terraform group is accredited, and the release
    /// does not serve terraform group at all. The audit refuses the
    /// accreditation of what it does not serve.
    #[test]
    fn a_cell_accredited_outside_the_service_is_refused() {
        let mut matrix = matrix();
        for cell in matrix.iter_mut() {
            if cell.format == RepositoryFormat::Terraform && cell.mode == RepositoryMode::Group {
                cell.declarable = true;
                cell.served = true;
                cell.status = Accreditation::NativeClient;
                cell.evidence = &["hsp158_terraform_modules_client"];
                cell.cases = &[];
                cell.note = "";
            }
        }
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("terraform group is not served: the accreditation is a fraud");
        assert!(
            failure.to_string().contains("terraform") && failure.to_string().contains("group"),
            "the explanation names the cell: {failure}"
        );
    }

    /// Marking a protocol-only cell as native-client accredited without real
    /// native-client evidence or with an HTTP-only suite must fail.
    #[test]
    fn protocol_only_modality_cannot_claim_native_client_accreditation() {
        // HSP-593 AC2 reconciled PyPI, NuGet, Go, RPM and APT proxy (and
        // APT group) with the native cases that already existed on
        // disk, so they are no longer the protocol-only example. The
        // maven proxy still is: the real `mvn` resolves through the
        // group, and no standalone mvn-against-proxy case exists.
        let maven_proxy = cell(RepositoryFormat::Maven2, RepositoryMode::Proxy);
        assert_eq!(maven_proxy.status, Accreditation::ProtocolOnly);
        assert!(maven_proxy.native_client_cases().next().is_none());

        let mut matrix = matrix();
        for cell in matrix.iter_mut() {
            if cell.format == RepositoryFormat::Maven2 && cell.mode == RepositoryMode::Proxy {
                cell.status = Accreditation::NativeClient;
            }
        }
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("native client status without native_client_evidence is a fraud");
        assert_eq!(
            failure,
            AuditFailure::NativeClientWithoutClientEvidence {
                format: "maven2",
                mode: "proxy",
            }
        );

        // The same fraud alone on the matrix: the cell keeps the protocol
        // case it really has and only its status is lifted to native
        // client. The audit finds a native client status with no native
        // client suite behind it.
        let fraudulent = ConformanceCell {
            status: Accreditation::NativeClient,
            ..maven_proxy
        };
        let failure = audit(&[fraudulent], RepositoryFormat::declared(), &served_pairs());
        assert!(
            failure.is_err(),
            "a native client status carried by an http-only case is a fraud"
        );
    }

    /// The release serves cargo group —the cell is in the served pairs—
    /// and a doctored matrix that lost its accreditation is refused: the
    /// client fails instead of trusting a modality nobody proves.
    #[test]
    fn a_modality_promised_without_evidence_is_refused() {
        let served = served_pairs();
        assert!(
            served.contains(&(RepositoryFormat::Cargo, RepositoryMode::Group)),
            "cargo group is served by this release"
        );
        let mut doctored = matrix();
        for cell in doctored.iter_mut() {
            if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Group {
                cell.status = Accreditation::NotSupported;
                cell.declarable = false;
                cell.served = false;
                cell.evidence = &[];
                cell.cases = &[];
            }
        }
        let failure = audit(&doctored, RepositoryFormat::declared(), &served)
            .expect_err("the doctored matrix serves cargo group without a single suite");
        assert!(
            failure.to_string().contains("cargo") && failure.to_string().contains("group"),
            "the explanation names the promise: {failure}"
        );
    }

    /// Erasing the suites of an accredited cell is the quiet fraud: the
    /// cell keeps its status and loses its proof.
    #[test]
    fn an_accreditation_without_suites_is_refused() {
        let mut matrix = matrix();
        for cell in matrix.iter_mut() {
            if cell.format == RepositoryFormat::Cargo && cell.mode == RepositoryMode::Hosted {
                cell.evidence = &[];
            }
        }
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("cargo hosted is accredited without a single suite");
        assert!(
            failure.to_string().contains("cargo"),
            "the explanation names the cell: {failure}"
        );
    }

    /// A refused cell that carries accreditation suites is a refusal that
    /// pretends to be served.
    #[test]
    fn a_refusal_with_accreditation_suites_is_refused() {
        let mut matrix = matrix();
        for cell in matrix.iter_mut() {
            if cell.format == RepositoryFormat::Helm && cell.mode == RepositoryMode::Hosted {
                cell.evidence = &["hsp121_helm_oci"];
            }
        }
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("helm hosted is refused and cannot carry accreditation suites");
        assert!(
            failure.to_string().contains("helm"),
            "the explanation names the cell: {failure}"
        );
    }

    /// Evidence that does not name the modality it accredits: the npm
    /// suite speaks of npm, and a proxy accreditation without the word
    /// proxy is an accreditation of nothing.
    #[test]
    fn evidence_that_does_not_name_the_modality_is_refused() {
        let npm_proxy = cell(RepositoryFormat::Npm, RepositoryMode::Proxy);
        let failure = accredits(
            &npm_proxy,
            "hsp111_npm_e2e",
            "npm hosted, and the publish of a package: nothing composed anywhere",
        )
        .expect_err("the suite does not name the modality");
        assert!(
            failure.detail.contains("proxy"),
            "the explanation names the modality: {failure}"
        );
    }

    /// A refusal proven in the dialect of the format: the refusal suite
    /// speaks of the format and of the modality it refuses. The subject is
    /// a cell the release still refuses (terraform has no group), because
    /// a refusal cannot be proven on a cell the release serves.
    #[test]
    fn a_refusal_suite_must_speak_of_the_format_and_the_modality() {
        let mut terraform_group = cell(RepositoryFormat::Terraform, RepositoryMode::Group);
        terraform_group.refusal_evidence = &["hsp900_terraform_group"];
        accredits(
            &terraform_group,
            "hsp900_terraform_group",
            "a terraform group is refused",
        )
        .expect_err("accredits refuses what refuses is for");
        refuses(
            &terraform_group,
            "hsp900_terraform_group",
            "a terraform group is refused explicitly",
        )
        .expect("the suite speaks of terraform and of the group it refuses");
        let failure = refuses(
            &terraform_group,
            "hsp900_terraform_group",
            "terraform, refusing a composed answer without naming it",
        )
        .expect_err("the suite does not name the modality it refuses");
        assert!(
            failure.detail.contains("group"),
            "the explanation names the modality: {failure}"
        );
    }

    /// A name that cannot be a suite of this workspace is refused before
    /// the client goes looking for the file.
    #[test]
    fn a_name_that_is_not_a_suite_is_refused_by_the_audit() {
        let mut matrix = matrix();
        for cell in matrix.iter_mut() {
            if cell.format == RepositoryFormat::Raw && cell.mode == RepositoryMode::Hosted {
                cell.evidence = &["Suite With Spaces"];
                cell.cases = &[];
            }
        }
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("a name with spaces and capitals is not a suite stem");
        assert!(
            failure.to_string().contains("Suite With Spaces"),
            "the explanation names the stem: {failure}"
        );
    }

    /// The matrix covers every declared format in every modality once:
    /// removing a cell is a hole the audit sees.
    #[test]
    fn a_matrix_with_a_hole_is_refused() {
        let matrix: Vec<ConformanceCell> = matrix()
            .into_iter()
            .filter(|cell| {
                !(cell.format == RepositoryFormat::Helm && cell.mode == RepositoryMode::Group)
            })
            .collect();
        let failure = audit(&matrix, RepositoryFormat::declared(), &served_pairs())
            .expect_err("helm/group is declared and cannot be missing");
        assert!(
            failure.to_string().contains("helm") && failure.to_string().contains("group"),
            "the explanation names the missing cell: {failure}"
        );
    }

    /// Control of the composed modalities: a case of the group can never
    /// accredit the proxy cell. The audit refuses the case whose modality
    /// is not the cell's, refuses the same concrete case declared for a
    /// second cell, and the content check refuses a body that does not
    /// exercise the modality the cell names.
    #[test]
    fn a_group_case_cannot_accredit_the_proxy_cell() {
        let npm_proxy = cell(RepositoryFormat::Npm, RepositoryMode::Proxy);
        let npm_group = cell(RepositoryFormat::Npm, RepositoryMode::Group);
        let group_case = npm_group
            .cases
            .iter()
            .find(|case| {
                case.case == "npm_installs_through_a_group_and_again_offline_from_the_cache"
            })
            .expect("the npm group case exists");

        // The lie in data: the group case, declared for the proxy cell
        // with the modality it really exercises. A forger also adds the
        // suite to the cell's evidence; the audit refuses the modality
        // mismatch of the case itself.
        let mut doctored = npm_proxy;
        doctored.evidence = &["hsp111_npm_e2e", "hsp111_npm_cli"];
        let mut lied = vec![*group_case];
        lied[0].modality = "group";
        doctored.cases = Box::leak(lied.into_boxed_slice());
        let failure = audit(&[doctored], RepositoryFormat::declared(), &served_pairs())
            .expect_err("a group case cannot accredit the proxy cell");
        assert!(
            failure.to_string().contains("another modality"),
            "the explanation names the modality mismatch: {failure}"
        );

        // The lie that hides the modality: the group case declared for the
        // proxy cell as if it exercised the proxy. The same concrete case
        // is already declared for the group cell, and one case accredits
        // one cell: the audit refuses the reuse.
        let honest_matrix = matrix();
        audit(
            &honest_matrix,
            RepositoryFormat::declared(),
            &served_pairs(),
        )
        .expect("the honest matrix holds before the doctored one");
        let mut whole = honest_matrix;
        for matrix_cell in whole.iter_mut() {
            if matrix_cell.format == RepositoryFormat::Npm
                && matrix_cell.mode == RepositoryMode::Proxy
            {
                matrix_cell.cases = std::slice::from_ref(group_case);
            }
        }
        let failure = audit(&whole, RepositoryFormat::declared(), &served_pairs())
            .expect_err("the group case is already the group cell's: one case, one cell");
        assert!(
            failure.to_string().contains("two cells"),
            "the explanation names the reuse: {failure}"
        );

        // And the machinery refuses a case that belongs to another cell:
        // verifying the raw group case against the raw proxy cell is not a
        // declaration this registry makes, and the verifier says so before
        // a single byte of prose is trusted.
        let raw_proxy = cell(RepositoryFormat::Raw, RepositoryMode::Proxy);
        let raw_group = cell(RepositoryFormat::Raw, RepositoryMode::Group);
        let group_case = *raw_group.cases.first().expect("the raw group case exists");
        let failure = verify_case(&raw_proxy, &group_case, "")
            .expect_err("the proxy cell does not declare the group case");
        assert!(
            failure.detail.contains("not one the cell"),
            "the explanation names the undeclared case: {failure}"
        );
    }

    /// Control of the observed side: a report that did not run the case,
    /// or ran it for another build, verifies nothing — whatever the case,
    /// the cell or the client.
    #[test]
    fn a_not_run_or_foreign_build_result_never_verifies() {
        let cargo_proxy = cell(RepositoryFormat::Cargo, RepositoryMode::Proxy);
        let case = cargo_proxy
            .cases
            .first()
            .expect("cargo proxy declares a concrete case");

        // No result at all.
        let verdict = verify_observation(case, &[], "b1", RepositoryFormat::Cargo);
        assert!(!verdict.is_verified());
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("no execution result")),
            "the absence is said: {verdict:?}"
        );

        // A result for another build: the SHA does not line up.
        let foreign = CaseObservation {
            suite: case.suite.to_string(),
            case: case.case.to_string(),
            outcome: Outcome::Pass,
            commit: "another-build".to_string(),
            client_version: Some("cargo 1.0".to_string()),
            route: Some("/cargo/proxy/...".to_string()),
        };
        let verdict = verify_observation(
            case,
            std::slice::from_ref(&foreign),
            "b1",
            RepositoryFormat::Cargo,
        );
        assert!(!verdict.is_verified());
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("another-build")),
            "the foreign build is named: {verdict:?}"
        );

        // A case that was selected but never executed.
        let not_run = CaseObservation {
            outcome: Outcome::NotRun,
            commit: "b1".to_string(),
            ..foreign.clone()
        };
        let verdict = verify_observation(
            case,
            std::slice::from_ref(&not_run),
            "b1",
            RepositoryFormat::Cargo,
        );
        assert!(!verdict.is_verified());
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("NOT_RUN")),
            "the not-run is said: {verdict:?}"
        );

        // A failure is a result, and it is not a verification.
        let failed = CaseObservation {
            outcome: Outcome::Fail,
            ..not_run.clone()
        };
        assert!(
            !verify_observation(
                case,
                std::slice::from_ref(&failed),
                "b1",
                RepositoryFormat::Cargo
            )
            .is_verified()
        );

        // An empty build declares nothing: no result can be attributed to
        // it, whatever the report carries.
        let passed = CaseObservation {
            suite: case.suite.to_string(),
            case: case.case.to_string(),
            outcome: Outcome::Pass,
            commit: "b1".to_string(),
            client_version: None,
            route: None,
        };
        let verdict = verify_observation(
            case,
            std::slice::from_ref(&passed),
            "   ",
            RepositoryFormat::Cargo,
        );
        assert!(!verdict.is_verified());
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("empty build")),
            "the empty build is refused: {verdict:?}"
        );

        // And the whole cell: one not-run among the cases, and the cell is
        // not verified.
        let verdict = verify_cell(&cargo_proxy, &[not_run], "b1");
        assert!(!verdict.is_verified());
    }

    /// A result that lines up — the case ran, held, on this exact build —
    /// verifies, and carries the client version and the route the run
    /// recorded.
    #[test]
    fn a_pass_on_this_build_verifies_with_its_route_and_client_version() {
        let cargo_proxy = cell(RepositoryFormat::Cargo, RepositoryMode::Proxy);
        let case = cargo_proxy.cases.first().expect("a declared case");
        let run = CaseObservation {
            suite: case.suite.to_string(),
            case: case.case.to_string(),
            outcome: Outcome::Pass,
            commit: "b1".to_string(),
            client_version: Some("cargo 1.75.0".to_string()),
            route: Some("/cargo/proxy/remote/crates.io".to_string()),
        };
        let verdict = verify_observation(
            case,
            std::slice::from_ref(&run),
            "b1",
            RepositoryFormat::Cargo,
        );
        assert!(verdict.is_verified());
        assert_eq!(verdict.commit(), Some("b1"));
        let Verification::Verified {
            client_version,
            route,
            ..
        } = verdict
        else {
            panic!("the verdict verifies");
        };
        assert_eq!(client_version.as_deref(), Some("cargo 1.75.0"));
        assert_eq!(route.as_deref(), Some("/cargo/proxy/remote/crates.io"));
    }

    /// Control of the declaration side: a mention in prose, a file name,
    /// or a helper that only shares the case's name is not a case. The
    /// suite on disk must hold the `#[test]` function itself.
    #[test]
    fn a_mention_in_prose_is_not_a_case() {
        let cargo_proxy = cell(RepositoryFormat::Cargo, RepositoryMode::Proxy);
        let case = cargo_proxy.cases.first().expect("a declared case");

        // A file whose text only mentions the function, without holding
        // it: no attribute, no body, no case.
        let prose = format!(
            "//! The plan names {}::{} and its Command::new of {}.\n\
             //! The file {} is where it will live some day.\n",
            case.suite, case.case, case.client, case.suite
        );
        let failure =
            verify_case(&cargo_proxy, case, &prose).expect_err("a mention in prose is not a case");
        assert!(
            failure.detail.contains("no test function"),
            "the explanation says the function is not there: {failure}"
        );

        // A helper that shares the name but is not a test: no attribute.
        let helper = format!("fn {}() {{ /* not a test, no attribute */ }}\n", case.case);
        let failure = verify_case(&cargo_proxy, case, &helper)
            .expect_err("a function without a test attribute is not a case");
        assert!(
            failure.detail.contains("no test function"),
            "the explanation says the attribute is missing: {failure}"
        );
    }

    /// The control the adversarial review of this registry demonstrated:
    /// a test whose body only speaks of its client inside comments — a
    /// `// TODO` with `Command::new("cargo")` in it, and a nested block
    /// comment with the client in it — is an empty test. The comments are
    /// prose, not code, and a client that is never invoked proves
    /// nothing: the case fails, and it is told that the client never ran.
    #[test]
    fn a_client_that_only_exists_in_comments_is_not_a_client() {
        let cargo_hosted = cell(RepositoryFormat::Cargo, RepositoryMode::Hosted);
        let forged = ConformanceCase {
            suite: "hsp119_cargo_cli",
            case: "a_body_that_only_comments_the_client",
            client: "cargo",
            modality: "hosted",
        };
        let forged_cell = ConformanceCell {
            evidence: &["hsp119_cargo_cli"],
            cases: Box::leak(vec![forged].into_boxed_slice()),
            ..cargo_hosted
        };
        let content = concat!(
            "#[test]\n",
            "fn a_body_that_only_comments_the_client() {\n",
            "    let the_suite = \"cargo\"; // the format is named, for the file-level rule\n",
            "    // TODO: Command::new(\"cargo\") publish the crate\n",
            "    /* planned: cargo build against the registry,\n",
            "       and a /* nested */ remark with Command::new(\"cargo\") in it */\n",
            "}\n",
        );
        let failure = verify_case(&forged_cell, &forged, content)
            .expect_err("a client that only exists in comments proves nothing");
        assert!(
            failure.detail.contains("drives no client process"),
            "the explanation says the client never runs: {failure}"
        );
    }

    /// A report that observes the same case twice — a `PASS` and a `FAIL`
    /// for one reference, say — contradicts itself, and a contradiction is
    /// never a verification: the report is refused when it is read, and a
    /// contradictory set of results that reaches the verdict anyway fails
    /// closed.
    #[test]
    fn a_report_that_reports_the_same_case_twice_verifies_nothing() {
        let cargo_proxy = cell(RepositoryFormat::Cargo, RepositoryMode::Proxy);
        let case = cargo_proxy.cases.first().expect("a declared case");
        let the_entry = |outcome: &str| {
            serde_json::json!({
                "suite": case.suite,
                "case": case.case,
                "outcome": outcome,
                "commit": "b1",
            })
        };
        let contradictory = serde_json::json!({
            "commit": "b1",
            "observations": [the_entry("pass"), the_entry("fail")],
        });
        let failure = parse_observation_report(&contradictory.to_string())
            .expect_err("a contradictory report is refused when it is read");
        assert!(
            failure.to_string().contains("one case, one run"),
            "the explanation names the contradiction: {failure}"
        );

        // And the verdict itself is fail-closed: even a set of results
        // that was built by hand and never went through the gate verifies
        // nothing when one reference is observed twice.
        let the_observation = |outcome: Outcome| CaseObservation {
            suite: case.suite.to_string(),
            case: case.case.to_string(),
            outcome,
            commit: "b1".to_string(),
            client_version: None,
            route: None,
        };
        let verdict = verify_observation(
            case,
            &[
                the_observation(Outcome::Pass),
                the_observation(Outcome::Fail),
            ],
            "b1",
            RepositoryFormat::Cargo,
        );
        assert!(!verdict.is_verified());
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("one case, one run")),
            "the verdict says why the two results verify nothing: {verdict:?}"
        );

        // One honest result on this build still verifies, duplicated-free.
        // The cargo proxy case is a native one, so its honest result
        // carries the identity of the client that ran it.
        let honest = CaseObservation {
            outcome: Outcome::Pass,
            client_version: Some("cargo 1.78.0".to_string()),
            route: Some("/cargo/cargo-proxy/reg".to_string()),
            ..the_observation(Outcome::Pass)
        };
        let verdict = verify_observation(case, &[honest], "b1", RepositoryFormat::Cargo);
        assert!(verdict.is_verified());
    }

    /// The verified-case count a reviewer reads before deciding whether
    /// a guarantee already has usable evidence for one build: a pass of
    /// this build counts (with the client identity a native case
    /// demands), and a NOT_RUN, a failure, a pass of another build, or
    /// an anonymous native pass counts as nothing. Two usable receipts
    /// for the same case count once: the count is of cases, never of
    /// receipts (HSP-593 amendment).
    #[test]
    fn counted_observations_are_only_the_ones_that_verify() {
        let cargo_proxy = cell(RepositoryFormat::Cargo, RepositoryMode::Proxy);
        let case = cargo_proxy.cases.first().expect("a declared case");
        let the_observation =
            |outcome: Outcome, commit: &str, version: Option<&str>| CaseObservation {
                suite: case.suite.to_string(),
                case: case.case.to_string(),
                outcome,
                commit: commit.to_string(),
                client_version: version.map(str::to_string),
                route: version.map(|_| "/cargo/cargo-proxy/reg".to_string()),
            };
        let observations = vec![
            // A usable receipt of this build: counts.
            the_observation(Outcome::Pass, "b1", Some("cargo 1.78.0")),
            // Selected but never executed: a name is not a run.
            the_observation(Outcome::NotRun, "b1", Some("cargo 1.78.0")),
            // Ran and did not hold: verifies nothing.
            the_observation(Outcome::Fail, "b1", Some("cargo 1.78.0")),
            // A pass of another build belongs to that build, not to b1.
            the_observation(Outcome::Pass, "b2", Some("cargo 1.78.0")),
            // An anonymous native pass is declared support, not a receipt.
            the_observation(Outcome::Pass, "b1", None),
        ];
        // A second usable receipt for the same case changes nothing:
        // the count is of distinct verified cases, so it stays 1 and
        // never reads as two cases (HSP-593 amendment).
        let mut observations = observations;
        observations.push(observations[0].clone());
        assert_eq!(
            count_verified_observations(case, &observations, "b1", RepositoryFormat::Cargo),
            1,
            "only the honest receipt of this build counts, and its duplicate counts once"
        );
        assert_eq!(
            count_verified_observations(case, &observations, "b2", RepositoryFormat::Cargo),
            1,
            "the same set answers for the build the question names"
        );
    }

    /// The identity a native pass carries got stricter in HSP-396 (F08):
    /// `npm unknown` — what the suite records when its version probe
    /// fails — names the client but no version, and it is declared
    /// support; a route of another format is the route of another case.
    /// The honest run still verifies: the rule refuses the anonymous and
    /// the misplaced, not the run.
    #[test]
    fn an_unknown_version_or_a_foreign_route_is_not_the_evidence_of_the_case() {
        let npm_hosted = cell(RepositoryFormat::Npm, RepositoryMode::Hosted);
        let case = *npm_hosted
            .cases
            .first()
            .expect("npm hosted declares its case");
        let the_run = |client_version: Option<&str>, route: Option<&str>| CaseObservation {
            suite: case.suite.to_string(),
            case: case.case.to_string(),
            outcome: Outcome::Pass,
            commit: "b1".to_string(),
            client_version: client_version.map(str::to_string),
            route: route.map(str::to_string),
        };

        // `npm unknown` names the tool and no version: the receipt of a
        // probe that failed is not the receipt of a run one can vouch
        // for, even with the route of the case in it.
        let unknown = the_run(Some("npm unknown"), Some("/npm/npm-hosted/@acme/widget"));
        let verdict = verify_observation(
            &case,
            std::slice::from_ref(&unknown),
            "b1",
            RepositoryFormat::Npm,
        );
        assert!(
            !verdict.is_verified(),
            "`npm unknown` is not the receipt of a vouchable run: {verdict:?}"
        );
        println!(
            "F08 VERDE (1/2): `npm unknown` + the case's own route -> {} ({})",
            verdict.as_str(),
            verdict.reason().unwrap_or_default()
        );
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("npm unknown")),
            "the verdict names the versionless receipt: {verdict:?}"
        );

        // A route of another format is the route of another case: the
        // cargo namespace is not where an npm case ran.
        let foreign = the_run(Some("npm 10.8.1"), Some("/cargo/cargo-proxy/reg"));
        let verdict = verify_observation(
            &case,
            std::slice::from_ref(&foreign),
            "b1",
            RepositoryFormat::Npm,
        );
        assert!(
            !verdict.is_verified(),
            "a route of another format is not this case's route: {verdict:?}"
        );
        println!(
            "F08 VERDE (2/2): foreign route `/cargo/cargo-proxy/reg` on an npm case -> {} ({})",
            verdict.as_str(),
            verdict.reason().unwrap_or_default()
        );
        assert!(
            verdict
                .reason()
                .is_some_and(|reason| reason.contains("/cargo/cargo-proxy/reg")),
            "the verdict names the foreign route: {verdict:?}"
        );

        // The honest run still verifies.
        let honest = the_run(Some("npm 10.8.1"), Some("/npm/npm-hosted/@acme/widget"));
        assert!(
            verify_observation(
                &case,
                std::slice::from_ref(&honest),
                "b1",
                RepositoryFormat::Npm
            )
            .is_verified(),
            "the honest receipt of this build still verifies"
        );

        // The word-level rule of the client version, directly: the
        // version has to name the client AND say which version ran.
        println!(
            "F08 table: client_version_is_compatible(\"npm\", \"npm 10.8.1\") -> {}",
            client_version_is_compatible("npm", "npm 10.8.1")
        );
        println!(
            "F08 table: client_version_is_compatible(\"mvn\", \"Apache Maven 3.9.9\") -> {}",
            client_version_is_compatible("mvn", "Apache Maven 3.9.9")
        );
        println!(
            "F08 table: client_version_is_compatible(\"npm\", \"npm unknown\") -> {}",
            client_version_is_compatible("npm", "npm unknown")
        );
        println!(
            "F08 table: client_version_is_compatible(\"npm\", \"npm\") -> {}",
            client_version_is_compatible("npm", "npm")
        );
        println!(
            "F08 table: client_version_is_compatible(\"npm\", \"pnpm 9.1.0\") -> {}",
            client_version_is_compatible("npm", "pnpm 9.1.0")
        );
        println!(
            "F08 table: route_is_of_format(Npm, \"/npm/npm-all/left-pad\") -> {}",
            route_is_of_format(RepositoryFormat::Npm, "/npm/npm-all/left-pad")
        );
        println!(
            "F08 table: route_is_of_format(Npm, \"/cargo/cargo-proxy/reg\") -> {}",
            route_is_of_format(RepositoryFormat::Npm, "/cargo/cargo-proxy/reg")
        );
        println!(
            "F08 table: route_is_of_format(Maven2, \"/repository/mvn-release/com/hodei/uat/lib\") -> {}",
            route_is_of_format(
                RepositoryFormat::Maven2,
                "/repository/mvn-release/com/hodei/uat/lib"
            )
        );
        assert!(client_version_is_compatible("npm", "npm 10.8.1"));
        assert!(client_version_is_compatible("mvn", "Apache Maven 3.9.9"));
        assert!(client_version_is_compatible("hf", "huggingface 0.24.6"));
        assert!(!client_version_is_compatible("npm", "npm unknown"));
        assert!(!client_version_is_compatible("npm", "npm"));
        assert!(!client_version_is_compatible("mvn", "maven"));
        assert!(!client_version_is_compatible("npm", "pnpm 9.1.0"));

        // And the route vocabulary is the one the wire mounts: per
        // format, with the shared surfaces the router actually mounts.
        assert!(route_is_of_format(
            RepositoryFormat::Npm,
            "/npm/npm-all/left-pad"
        ));
        assert!(route_is_of_format(
            RepositoryFormat::Maven2,
            "/repository/mvn-release/com/hodei/uat/lib"
        ));
        assert!(route_is_of_format(
            RepositoryFormat::Raw,
            "/repository/releases/file.bin"
        ));
        assert!(route_is_of_format(
            RepositoryFormat::Oci,
            "/v2/hodei/api/manifests/1.0"
        ));
        assert!(route_is_of_format(
            RepositoryFormat::Rpm,
            "/yum/rpm-repo/repodata/repomd.xml"
        ));
        assert!(!route_is_of_format(
            RepositoryFormat::Cargo,
            "/npm/npm-all/left-pad"
        ));
        assert!(!route_is_of_format(RepositoryFormat::Npm, ""));
        assert!(!route_is_of_format(
            RepositoryFormat::Npm,
            "/cargo/cargo-proxy/reg"
        ));
    }

    /// HSP-593 AC1: on the current collection the per-case count
    /// distinguishes the native cases from the protocol ones. At the
    /// intake of HSP-593 the collection held 77 cases — 49 native and
    /// 28 protocol by `is_native_for`; AC2 then declared seven native
    /// cases that already existed on disk (PyPI, NuGet, Go, RPM and
    /// npm against their direct proxies, and APT against proxy and
    /// group), so the pinned totals move to 84 = 56 + 28 and the
    /// protocol side
    /// does not move at all: no protocol case was relabeled native.
    #[test]
    fn the_count_distinguishes_native_and_protocol_cases_on_the_current_collection() {
        let counts = count_cases(&matrix()).expect("the registry counts without duplicates");
        assert_eq!(
            counts,
            CaseCounts {
                total: 84,
                native: 56,
                protocol: 28,
            },
            "49 native + 28 protocol at intake, plus the seven AC2 native cases reconciled \
             in HSP-593; a total that shrinks or relabels is a gutted evidence table"
        );
        assert_eq!(counts.native + counts.protocol, counts.total);
    }

    /// HSP-593 AC1: a mixed cell counts each case by its own client.
    /// One native case accredits the cell's status; it does not turn
    /// the protocol cases declared beside it into native ones.
    #[test]
    fn a_mixed_cell_counts_each_case_by_its_own_client() {
        static CASES: &[ConformanceCase] = &[
            ConformanceCase {
                suite: "hsp119_cargo_cli",
                case: "cargo_publishes_adds_and_builds_against_the_registry",
                client: "cargo",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "hsp119_cargo_e2e",
                case: "a_crate_is_published_and_served_with_its_index",
                client: "http",
                modality: "hosted",
            },
        ];
        let mixed = ConformanceCell {
            format: RepositoryFormat::Cargo,
            mode: RepositoryMode::Hosted,
            dialect: "",
            declarable: true,
            served: true,
            status: Accreditation::NativeClient,
            evidence: &["hsp119_cargo_cli", "hsp119_cargo_e2e"],
            cases: CASES,
            refusal_evidence: &[],
            note: "",
        };
        assert_eq!(mixed.native_case_count(), 1);
        assert_eq!(mixed.protocol_case_count(), 1);
        assert_eq!(
            count_cases(&[mixed]).expect("one native, one protocol"),
            CaseCounts {
                total: 2,
                native: 1,
                protocol: 1,
            }
        );
        // And the galaxy group cell the registry really declares is
        // mixed in the same way: two ansible cases, eight wire cases.
        let galaxy_group = cell(RepositoryFormat::Galaxy, RepositoryMode::Group);
        assert_eq!(galaxy_group.native_case_count(), 2);
        assert_eq!(galaxy_group.protocol_case_count(), 8);
    }

    /// HSP-593 AC1: a duplicated case is an explicit error at counting
    /// time, never a double count — the counting-time twin of the
    /// audit's `CaseReused` rule.
    #[test]
    fn a_duplicated_case_is_an_explicit_error_never_a_double_count() {
        static CASES: &[ConformanceCase] = &[
            ConformanceCase {
                suite: "hsp119_cargo_cli",
                case: "cargo_publishes_adds_and_builds_against_the_registry",
                client: "cargo",
                modality: "hosted",
            },
            ConformanceCase {
                suite: "hsp119_cargo_cli",
                case: "cargo_publishes_adds_and_builds_against_the_registry",
                client: "http",
                modality: "hosted",
            },
        ];
        let duplicated = ConformanceCell {
            format: RepositoryFormat::Cargo,
            mode: RepositoryMode::Hosted,
            dialect: "",
            declarable: true,
            served: true,
            status: Accreditation::NativeClient,
            evidence: &["hsp119_cargo_cli"],
            cases: CASES,
            refusal_evidence: &[],
            note: "",
        };
        assert_eq!(
            count_cases(&[duplicated]),
            Err(CountFailure::DuplicatedCase {
                reference: "hsp119_cargo_cli::cargo_publishes_adds_and_builds_against_the_registry"
                    .to_string(),
            })
        );
    }
}
