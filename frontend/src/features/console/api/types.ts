/**
 * The shapes that the API answers with.
 *
 * They are the shapes of the contract, and they keep the names that the
 * contract uses: a console that renames what the API says is a console
 * that disagrees with it, and the disagreement shows up in the bugs
 * nobody can reproduce.
 */

import type { components, paths } from '@/shared/types/api-contract.generated';

/**
 * A repository format identifier on the wire.
 *
 * The deployment capabilities endpoint is the source of truth for which
 * formats are served; the frontend does not maintain a closed allowlist.
 */
export type RepositoryFormat = string;

export type RepositoryMode = 'hosted' | 'proxy' | 'group';

export type ServeChannel = 'open' | 'trusted';

export type TrustState = 'quarantined' | 'trusted';

/** Where the bytes live: with everybody, or with the account. */
export type DigestScope = 'global' | 'account_partitioned';

export interface ContentDigest {
  algorithm: string;
  value: string;
}

/** A repository of the catalog, as the console sees it. */
export type RepositorySummary = components['schemas']['RepositorySummary'];

/** The repositories of the account that the principal may read. */
export type RepositoryList = components['schemas']['RepositoryList'];

/** Conformance accreditation level reported by `/api/v1/capabilities`. */
export type AccreditationStatus =
  | 'native_client'
  | 'protocol_only'
  | 'not_supported';

/**
 * The observed conformance verdict for one declared case, as the
 * deployment reports it (`conformance.cases[]` of a cell).
 */
export type CaseConformance = components['schemas']['CaseConformance'];

/**
 * What the deployment knows about the observed conformance of one
 * `(format, mode)` cell (`conformance` of a mode capability).
 *
 * A deployment that declares neither a build commit nor a conformance
 * report omits the whole block: the absence of the field is the absence
 * of an observation, and it is never shown as a verification.
 */
export type CellConformance = components['schemas']['CellConformance'];

/** Operational details of one `(format, mode)` cell in this deployment. */
export type ModeCapability = components['schemas']['ModeCapability'];

/** What a format admits. */
export type FormatCapability = components['schemas']['FormatCapability'];

/** Availability of one deployment-level feature or dependency. */
export interface DeploymentFeatureCapability {
  available: boolean;
  reason?: string;
}

/** Deployment-level capabilities reported by `/api/v1/capabilities`. */
export interface DeploymentCapabilities {
  repository_creation?: DeploymentFeatureCapability;
  catalog_search?: DeploymentFeatureCapability;
  proxy?: DeploymentFeatureCapability;
  apt_snapshots?: DeploymentFeatureCapability;
  rpm_snapshots?: DeploymentFeatureCapability;
  trusted_channel?: DeploymentFeatureCapability;
  promotions?: DeploymentFeatureCapability;
  signed_urls?: DeploymentFeatureCapability;
  trusted_publishers?: DeploymentFeatureCapability;
  investigations?: DeploymentFeatureCapability;
  // Declared by deployments that offer the matching console surface;
  // their absence in a complete answer means the surface is not offered.
  token_management?: DeploymentFeatureCapability;
  profile_management?: DeploymentFeatureCapability;
}

/** What can be created and operated in this deployment. */
export type Capabilities =
  paths['/api/v1/capabilities']['get']['responses'][200]['content']['application/json'];

/** An asset found by the search. */
export interface SearchHit {
  repository: string;
  format: RepositoryFormat;
  asset_path: string;
  package_name: string;
  package_version: string;
  digest: ContentDigest;
  size_bytes: number;
  trust_state: TrustState;
  updated_at: string;
}

/**
 * A page of the search.
 *
 * The total is `null` when it could not be counted: there are more
 * matches than the API counts, and it says that there are more without
 * saying how much. A total that was not counted is not a total.
 */
export interface SearchPage {
  total: number | null;
  more: boolean;
  limit: number;
  offset: number;
  results: SearchHit[];
}

/** Where the bytes are. */
export interface BlobView {
  digest: ContentDigest;
  scope: DigestScope;
  size_bytes: number;
  updated_at: string;
}

/** What was published, as it was published. */
export interface PublishedView {
  package_name: string;
  package_version: string;
  digest: ContentDigest;
  size_bytes: number;
  published_at: string;
}

/** A manifest that hangs from another one. */
export interface ReferrerView {
  asset_path: string;
  digest: ContentDigest;
  size_bytes: number;
  subject: ContentDigest;
}

/** The line of the manifests. */
export interface LineageView {
  subject: ContentDigest | null;
  referrers: ReferrerView[];
}

/** The decision that grants a content. */
export interface DecisionView {
  decision_id: string;
  actor: string;
  granted_at: string;
}

/** What has been decided about the content. */
export interface TrustView {
  state: TrustState;
  decision: DecisionView | null;
}

/**
 * One dimension of the trust profile.
 *
 * The state is a word and not a flag: "there is no evidence" is not
 * "the evidence is there and it holds", and a boolean cannot tell them
 * apart.
 */
export interface TrustDimension {
  name: string;
  state: string;
  evidence: unknown[];
  reason?: string;
}

/** The subject of a profile, as the HRN is serialized. */
export interface HrnView {
  partition: string;
  service: string;
  /** The region is not there when the resource is global. */
  region?: string;
  account_id: string;
  resource_type: string;
  resource_id: string;
}

/** The profile of the trust, dimension by dimension. */
export interface TrustProfile {
  subject: HrnView;
  dimensions: TrustDimension[];
}

/** What the evidence says about the content. */
export interface CapsuleView {
  subject: string;
  version: string;
  content_hash: string;
  profile: TrustProfile;
}

/** A server-selected content operation, never an arbitrary URL. */
export type DownloadAction =
  | {
      kind: 'direct';
      surface: 'repository' | 'npm';
      repository: string;
      path: string;
    }
  | { kind: 'unavailable'; reason: string };

/**
 * The promotion the service previews for this principal.
 *
 * A capability preview: the service evaluated the promotion permission
 * on the repository, and the answer governs the presentation only. It
 * grants nothing —the promotion still decides when it is asked— and an
 * absent field (a payload without a preview) decides nothing either,
 * so the action keeps its ordinary presentation.
 */
export type PromoteAction =
  | { kind: 'available' }
  | { kind: 'unavailable'; reason: string };

/** The detail of a package. */
export interface PackageView {
  repository: string;
  asset_path: string;
  package_name: string;
  package_version: string;
  digest: ContentDigest;
  size_bytes: number;
  updated_at: string;
  download: DownloadAction;
  promote?: PromoteAction;
  blob: BlobView;
  published: PublishedView;
  lineage: LineageView;
  capsule: CapsuleView;
  trust: TrustView;
}

/** The answer of a promotion. */
export type PromotionResult = components['schemas']['PromoteResponse'];

/** The answer of a revocation. */
export type RevokeResult = components['schemas']['RevokeResponse'];

/** The body of a creation of a repository. */
export type CreateRepositoryBody =
  components['schemas']['CreateRepositoryBody'];

/** The effective configuration of a repository, redacted, as served. */
export type RepositoryConfiguration =
  components['schemas']['ConfigurationView'];

/**
 * One configuration action the service previews for this principal.
 *
 * A capability preview, as the promotion preview is: the service
 * evaluated the permission on the repository, and the answer governs
 * the presentation only. It grants nothing —every write still
 * decides when it is asked— and an absent preview (a payload without
 * one) decides nothing either, so the action is presented without
 * authorization until a conclusive preview replaces it.
 */
export type ConfigurationAction =
  components['schemas']['ConfigurationActionView'];

/** The body of an edit of the configuration: tags, admission, freeze and the read version. */
export type PatchRepositoryConfigurationBody =
  components['schemas']['PatchConfigurationBody'];

/** The admission declaration an edit may declare. */
export type RepositoryAdmissionDeclaration =
  components['schemas']['AdmissionChange'];

/** The freeze declaration of the dedicated freeze operations. */
export type RepositoryFreezeDeclaration = components['schemas']['FreezeChange'];

/** The answer of a freeze or release operation. */
export type RepositoryFreezeResult = components['schemas']['FreezeView'];

/** A trusted publisher, exactly as the registry serves it. */
export type TrustedPublisher = components['schemas']['TrustedPublisher'];

/** What an administrator sends to register a trusted publisher. */
export type PublisherSpecBody = components['schemas']['PublisherSpec'];

/** The class of an investigation finding. */
export type InvestigationFindingKind =
  | 'verified_fact'
  | 'evidence_backed_claim'
  | 'inference'
  | 'uncertainty'
  | 'recommendation';

/** The verification status of an investigation finding. */
export type InvestigationVerificationStatus =
  | 'verified'
  | 'unverified'
  | 'contradicted'
  | 'unverifiable';

/** A finding returned by an investigation report. */
export interface InvestigationFinding {
  kind: InvestigationFindingKind;
  statement: string;
  citations: string[];
  status: InvestigationVerificationStatus;
  basis: string;
}

/** How much of the available scope was included in the report. */
export type InvestigationCoverage =
  | 'complete'
  | { partial: { omitted: number } };

/** The kind of resource stamped in an investigation read-set. */
export type InvestigationReadStampKind = 'evidence' | 'relation' | 'policy';

/** A digest-verified stamp of a resource read during investigation. */
export interface InvestigationReadStamp {
  kind: InvestigationReadStampKind;
  resource: string;
  verified_by: string;
}

/** The manifest of sources and stamps read during investigation. */
export interface InvestigationReadSet {
  generations: Array<[string, number]>;
  stamps: InvestigationReadStamp[];
}

/** The request body for `POST /api/v1/investigations`. */
export interface InvestigationRequest {
  subject: string;
  question?: string;
  max_evidence?: number;
  max_relations?: number;
  max_bytes?: number;
}

/** The versioned report returned by `POST /api/v1/investigations`. */
export interface InvestigationReport {
  schema_version: string;
  subject: string;
  findings: InvestigationFinding[];
  coverage: InvestigationCoverage;
  read_set: InvestigationReadSet;
}

/** A citation id is opaque; only the backend resolves it within a subject. */
export type CitationRequest = components['schemas']['CitationRequest'];

/** A bounded, redacted read of one citation at the time of the request. */
export type CitationView = components['schemas']['CitationView'];

/** The verdict of an on-demand investigation freshness check. */
export type InvestigationFreshnessStatus = 'current' | 'stale' | 'unknown';

/** How a referenced item changed when an investigation report is stale. */
export type InvestigationChangeKind = 'added' | 'removed' | 'gone' | 'changed';

/** A reference that moved since the investigation report was produced. */
export interface InvestigationChangedReference {
  source: string;
  kind: InvestigationReadStampKind;
  resource: string;
  evidence: string;
  what: InvestigationChangeKind;
}

/** The request body for `POST /api/v1/investigations/freshness`. */
export interface FreshnessRequest {
  subject: string;
  read_set: InvestigationReadSet;
}

/** The response returned by `POST /api/v1/investigations/freshness`. */
export interface FreshnessResponse {
  status: InvestigationFreshnessStatus;
  changed?: InvestigationChangedReference[];
  reason?: string;
}

/**
 * The quota limits declared by the deployment.
 *
 * Unconfigured limits are `null` rather than invented ceilings.
 */
export type QuotaLimits = AccountUsage['limits'];

/**
 * The usage and quota ledger of the caller's own account.
 *
 * A deployment without quotas returns `null` for unconfigured limits,
 * and an account with no uploads yet returns zeros rather than a 404.
 */
export type AccountUsage =
  paths['/api/v1/account/usage']['get']['responses'][200]['content']['application/json'];

/** One stated event of the caller's durable audit history. */
export type AuditEvent = components['schemas']['AuditEventView'];

/** One cursor page of the audit history, newest first. */
export type AuditEventsPage = components['schemas']['AuditEventsPage'];

/** One source of the deployment's audit delivery, with its queue signals. */
export type AuditSource = components['schemas']['AuditSourceView'];

/** The state of every audit delivery source. */
export type AuditSources = components['schemas']['AuditSourcesView'];

/** The contextual risk assessment of one artifact of the caller's account. */
export type RiskAssessment = components['schemas']['RiskAssessmentView'];

/** The admitted runtime observations of one artifact. */
export type RuntimeObservations =
  components['schemas']['RuntimeObservationsView'];

/** One admitted deployment observation still asserted in the graph. */
export type RuntimeObservation =
  components['schemas']['RuntimeObservationView'];

/** The registered use of one exact repository/digest triple. */
export type ArtifactUsage = components['schemas']['ArtifactUsageView'];
