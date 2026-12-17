/**
 * The console coverage map: where every area of the served contract
 * lives in this console, said by the console itself.
 *
 * This registry is the single source of that statement. Each entry
 * names the served API paths of one area and declares how the console
 * treats the area:
 * - `in-console`: a real screen exists; the entry links to it;
 * - `requires-administration`: a real screen exists, but only for a
 *   principal the service admits to the administrative surface; the
 *   entry links to that screen;
 * - `api-only`: there is no console screen for the area — by design
 *   (MCP, metrics, health probes) or for now (the derived screens land
 *   in their own tasks). An `api-only` entry carries no link, because
 *   a link to a screen that does not cover the area would be a lie
 *   with a href.
 *
 * How this registry is kept from rotting, without parsing the served
 * contract in the browser at runtime (a build-time document the
 * console must never fetch to know itself):
 * - `apiPaths` is typed against the generated contract (`keyof paths`),
 *   so renaming or removing a served path breaks the type-check here,
 *   next to the generated types `npm run type-check` already verifies
 *   against `docs/openapi/served.json`;
 * - a test reads that same served document and fails unless the union
 *   of `apiPaths` is exactly its set of paths — an operation the
 *   contract adds without an entry here fails the suite instead of
 *   silently missing from the map;
 * - the same test matches every linked entry against the real router
 *   configuration, so a linked screen that disappears fails instead
 *   of leaving a confident dead link;
 * - every entry declares its served `operations` (`METHOD path`), and
 *   the same test contrasts their union, method and route, against
 *   the served document — so an operation added to the contract
 *   without a method here fails, and an API-only row can name its
 *   contract without inventing a screen.
 *
 * Whether a linked screen may actually be opened is a second
 * statement, resolved at read time by `resolveCoverageAvailability`
 * from the same signals the screens themselves obey: the deployment
 * declaration (`deploymentFeatures`) and, for the administrative
 * surface, the admitted principal (`administrativeCapability`). A
 * screen exists in the product, the installation may not offer it,
 * and the account may not use it — three facts the map keeps apart
 * instead of collapsing into the badge. Where a signal has not
 * answered, the resolution says what is still missing instead of
 * guessing; and no resolution is ever derived from the mere presence
 * of an operation in the served contract: an operation the contract
 * announces proves the release knows it, never that this deployment
 * has it wired and mounted.
 *
 * When a derived screen lands (observability, repository management,
 * trusted publishers), its entry flips treatment and gains its link
 * in this file — that edit is the extension point, and the tests
 * above are what keep the flip honest.
 */

import type { AdministrativeCapability } from '@/shared/api/session';
import type { paths } from '@/shared/types/api-contract.generated';

import { DEPLOYMENT_FEATURE_LABELS } from './actionRegistry';
import type {
  DeploymentFeature,
  DeploymentFeatureAvailability,
} from './deploymentFeatures';

/** A path of the served contract, as the generated types name it. */
export type ServedApiPath = keyof paths;

/** How the console treats one area of the served contract. */
export type CoverageTreatment =
  | 'in-console'
  | 'api-only'
  | 'requires-administration';

/** The label of a treatment, as the console names it. */
export const COVERAGE_TREATMENT_LABELS: Record<CoverageTreatment, string> = {
  'in-console': 'In the console',
  'api-only': 'API only',
  'requires-administration': 'Requires administration',
};

/** One area of the served contract and its treatment in the console. */
interface CoverageAreaBase {
  /** Stable slug of the area; the row test id is derived from it. */
  id: string;
  /** The name of the area, as a person looks for it. */
  label: string;
  /**
   * The served paths of the area. Together the entries partition the
   * served contract: every path appears exactly once (the
   * administration hub declares none, because no served operation is
   * named for it).
   */
  apiPaths: readonly ServedApiPath[];
  /**
   * The served operations of the area, as `METHOD path`. Together the
   * entries partition the served operations exactly as the paths
   * partition the served routes; the map test contrasts both.
   */
  operations: readonly string[];
  /**
   * Why the area is treated this way, in one honest sentence. For an
   * `api-only` area this is the destination: the motive is the whole
   * entry, because there is no screen to go to.
   */
  reason: string;
  /**
   * The deployment feature that offers this area, when only some
   * deployments do. Its verdict comes from the deployment declaration
   * (`deploymentFeatures`), never from the presence of the area's
   * operations in the served contract.
   */
  deploymentFeature?: DeploymentFeature;
  /**
   * How the account dimension is decided for this area, when it is
   * not the treatment's. `server-decided` names a screen that opens
   * for any signed-in principal and is refused or allowed in place,
   * operation by operation, by the service.
   */
  access?: 'server-decided';
}

/** An area a real screen covers: the link is part of the claim. */
interface LinkedCoverageArea extends CoverageAreaBase {
  treatment: 'in-console' | 'requires-administration';
  /** The console route of the real screen. */
  link: string;
  /** What the link says, naming the screen it opens. */
  linkLabel: string;
}

/** An area with no screen: nothing to link, and the entry says why. */
interface ApiOnlyCoverageArea extends CoverageAreaBase {
  treatment: 'api-only';
}

export type CoverageArea = LinkedCoverageArea | ApiOnlyCoverageArea;

/**
 * The coverage of the served contract, area by area. Order is the
 * reading order of the map: what you can do here first, what needs
 * administration next, and what is API-only last.
 */
export const COVERAGE_MAP: readonly CoverageArea[] = [
  {
    id: 'repositories',
    label: 'Repositories — list and create',
    apiPaths: ['/api/v1/catalog/repositories'],
    operations: [
      'GET /api/v1/catalog/repositories',
      'POST /api/v1/catalog/repositories',
    ],
    treatment: 'in-console',
    link: '/console/repositories',
    linkLabel: 'Open Repositories',
    reason:
      'List the repositories you may read, create new ones, and see a client connection example per format. Configuration and freeze are declared separately below.',
  },
  {
    id: 'search',
    label: 'Artifact search and browse',
    apiPaths: ['/api/v1/search', '/api/v1/packages/{repository}/{path}'],
    operations: [
      'GET /api/v1/search',
      'GET /api/v1/packages/{repository}/{path}',
    ],
    treatment: 'in-console',
    link: '/console/browse',
    linkLabel: 'Open Artifacts',
    reason:
      'The canonical browse screen searches the catalog and opens the JSON detail of an artifact — repository, path with every segment, digest and the download and promote actions — from the same screen.',
  },
  {
    id: 'promotions',
    label: 'Promotions',
    apiPaths: ['/api/v1/promotions', '/api/v1/promotions/revoke'],
    operations: ['POST /api/v1/promotions', 'POST /api/v1/promotions/revoke'],
    treatment: 'in-console',
    link: '/console/browse',
    linkLabel: 'Open an artifact from Artifacts',
    reason:
      'Promote and revoke live in the artifact detail, reached by opening an artifact from browse.',
  },
  {
    id: 'investigations',
    label: 'Investigations',
    apiPaths: [
      '/api/v1/investigations',
      '/api/v1/investigations/freshness',
      '/api/v1/investigations/citations',
    ],
    operations: [
      'POST /api/v1/investigations',
      'POST /api/v1/investigations/freshness',
      'POST /api/v1/investigations/citations',
    ],
    deploymentFeature: 'investigations',
    treatment: 'in-console',
    link: '/console/browse',
    linkLabel: 'Open an artifact from Artifacts',
    reason:
      'A contextual, read-only investigation panel in the artifact detail Evidence tab, with freshness check and citation resolution.',
  },
  {
    id: 'account-usage',
    label: 'Account usage',
    apiPaths: ['/api/v1/account/usage'],
    operations: ['GET /api/v1/account/usage'],
    treatment: 'in-console',
    link: '/console/usage',
    linkLabel: 'Open Account usage',
    reason:
      'Usage and limits of your own account, taken from the verified credential.',
  },
  {
    id: 'capabilities',
    label: 'Capabilities',
    apiPaths: ['/api/v1/capabilities'],
    operations: ['GET /api/v1/capabilities'],
    treatment: 'in-console',
    link: '/console/repositories',
    linkLabel: 'Capability explorer (this page)',
    reason:
      'This explorer: served, accredited and observed coverage per format and modality.',
  },
  {
    id: 'trusted-publishers',
    label: 'Trusted publishers',
    apiPaths: [
      '/api/v1/trusted-publishers/{repository}',
      '/api/v1/trusted-publishers/{repository}/{id}',
    ],
    operations: [
      'GET /api/v1/trusted-publishers/{repository}',
      'PUT /api/v1/trusted-publishers/{repository}/{id}',
      'DELETE /api/v1/trusted-publishers/{repository}/{id}',
    ],
    deploymentFeature: 'trustedPublishers',
    access: 'server-decided',
    treatment: 'in-console',
    link: '/console/repositories',
    linkLabel: 'Open Repositories',
    reason:
      'Who may publish to each repository — its exact OIDC issuer, audience, subject and pinned claims — is listed, registered and removed in the management section of the repository card.',
  },
  {
    id: 'administration',
    label: 'Administration area',
    apiPaths: [],
    operations: [],
    treatment: 'requires-administration',
    link: '/admin',
    linkLabel: 'Open Administration',
    reason:
      'Access Policies, Policy Studio and API Tokens are offered from here when this deployment declares them; User Management is not offered anywhere in this console — no screen manages users here, and its address says why while your session stays open. Without an administrator role the area lists its sections and refuses; your session stays open.',
  },
  {
    id: 'iam-policies',
    label: 'Access policies (IAM)',
    apiPaths: [
      '/api/v1/iam/policies',
      '/api/v1/iam/policies/get',
      '/api/v1/iam/policies/update',
      '/api/v1/iam/policies/delete',
    ],
    operations: [
      'GET /api/v1/iam/policies',
      'POST /api/v1/iam/policies',
      'POST /api/v1/iam/policies/get',
      'PUT /api/v1/iam/policies/update',
      'DELETE /api/v1/iam/policies/delete',
    ],
    access: 'server-decided',
    treatment: 'requires-administration',
    link: '/settings/policies',
    linkLabel: 'Open Access Policies',
    reason:
      'List, read, create, update and delete policies. The screen exists; the service refuses principals without the permission and the page says so in place.',
  },
  {
    id: 'policy-studio',
    label: 'Policy Studio',
    apiPaths: [
      '/api/v1/policy-studio/activate',
      '/api/v1/policy-studio/head',
      '/api/v1/policy-studio/history',
      '/api/v1/policy-studio/revisions',
      '/api/v1/policy-studio/rollback',
      '/api/v1/policy-studio/simulate',
      '/api/v1/policy-studio/validate',
    ],
    operations: [
      'POST /api/v1/policy-studio/activate',
      'GET /api/v1/policy-studio/head',
      'GET /api/v1/policy-studio/history',
      'GET /api/v1/policy-studio/revisions',
      'POST /api/v1/policy-studio/revisions',
      'POST /api/v1/policy-studio/rollback',
      'POST /api/v1/policy-studio/simulate',
      'POST /api/v1/policy-studio/validate',
    ],
    access: 'server-decided',
    treatment: 'requires-administration',
    link: '/console/policy-studio',
    linkLabel: 'Open Policy Studio',
    reason:
      'Edit, validate, simulate, activate and roll back the trust policy. The screen exists; the service refuses principals without the permission.',
  },
  {
    id: 'catalog-configuration',
    label: 'Repository configuration and freeze',
    apiPaths: [
      '/api/v1/catalog/repositories/{name}/configuration',
      '/api/v1/catalog/repositories/{name}/freeze',
    ],
    operations: [
      'GET /api/v1/catalog/repositories/{name}/configuration',
      'PATCH /api/v1/catalog/repositories/{name}/configuration',
      'PUT /api/v1/catalog/repositories/{name}/freeze',
      'DELETE /api/v1/catalog/repositories/{name}/freeze',
    ],
    treatment: 'in-console',
    link: '/console/repositories',
    linkLabel: 'Open Repositories',
    reason:
      'Reading and changing a repository configuration, and freezing or unfreezing it, happen in the management section of the repository card.',
  },
  {
    id: 'iam-evaluate',
    label: 'IAM policy evaluation',
    apiPaths: ['/api/v1/iam/evaluate'],
    operations: ['POST /api/v1/iam/evaluate'],
    access: 'server-decided',
    treatment: 'requires-administration',
    link: '/settings/policies',
    linkLabel: 'Open Access Policies',
    reason:
      'Simulate an IAM decision (principal, action and resource) against the policies attached to the principal: the Access Policies screen asks the service and shows its answer as it came. The simulation saves nothing and grants nothing; the service refuses principals without the permission.',
  },
  {
    id: 'policies',
    label: 'Policy evaluation and validation',
    apiPaths: ['/api/v1/policies/evaluate', '/api/v1/policies/validate'],
    operations: [
      'POST /api/v1/policies/evaluate',
      'POST /api/v1/policies/validate',
    ],
    treatment: 'api-only',
    reason:
      'No console screen for these operations. Policy Studio above is a different surface.',
  },
  {
    id: 'evidence',
    label: 'Evidence admissions and detail',
    apiPaths: ['/api/v1/evidence/admissions', '/api/v1/evidence/{id}'],
    operations: [
      'POST /api/v1/evidence/admissions',
      'GET /api/v1/evidence/{id}',
    ],
    treatment: 'api-only',
    reason:
      'No screen for these operations. The artifact detail shows capsule evidence dimensions from the package view; it does not call them.',
  },
  {
    id: 'provenance',
    label: 'Provenance',
    apiPaths: ['/api/v1/provenance'],
    operations: ['GET /api/v1/provenance'],
    treatment: 'api-only',
    reason:
      'No screen for this operation. The artifact detail Relationships tab shows lineage from the package view.',
  },
  {
    id: 'capsules',
    label: 'Capsules',
    apiPaths: ['/api/v1/capsules'],
    operations: ['GET /api/v1/capsules'],
    treatment: 'api-only',
    reason:
      'No screen for this operation. The artifact detail shows capsule metadata from the package view.',
  },
  {
    id: 'audit',
    label: 'Audit events',
    apiPaths: ['/api/v1/audit/events'],
    operations: ['GET /api/v1/audit/events'],
    treatment: 'in-console',
    link: '/console/activity',
    linkLabel: 'Open Activity',
    reason:
      'Your account audit history is the spine of the Activity timeline: cursor-paginated, newest first, with client-side time, entity and delivery filters over the loaded entries.',
  },
  {
    id: 'risk',
    label: 'Risk assessments',
    apiPaths: ['/api/v1/risk/assessments'],
    operations: ['GET /api/v1/risk/assessments'],
    treatment: 'in-console',
    link: '/console/activity',
    linkLabel: 'Open Activity from an artifact',
    reason:
      'The contract assesses one artifact at a time (the HRN is required), so the assessment joins the Activity line at its generated time when the line is opened scoped from the artifact detail.',
  },
  {
    id: 'runtime',
    label: 'Runtime observations',
    apiPaths: ['/api/v1/runtime/observations'],
    operations: ['GET /api/v1/runtime/observations'],
    treatment: 'in-console',
    link: '/console/activity',
    linkLabel: 'Open Activity from an artifact',
    reason:
      'Admitted observations of one artifact (the HRN is required) join the Activity line at their last-seen time when scoped from the artifact detail, with the inventory coverage declared beside them.',
  },
  {
    id: 'observability',
    label: 'Observability sources and artifact usage',
    apiPaths: [
      '/api/v1/observability/sources',
      '/api/v1/observability/artifact-usage',
    ],
    operations: [
      'GET /api/v1/observability/sources',
      'GET /api/v1/observability/artifact-usage',
    ],
    treatment: 'in-console',
    link: '/console/activity',
    linkLabel: 'Open Activity',
    reason:
      'Delivery sources facet the Activity line as declared queue state (counts only; events carry their own delivery state), and the hourly usage windows of one exact repository/digest join the line when scoped from the artifact detail. Account usage above is a different operation.',
  },
  {
    id: 'knowledge',
    label: 'Knowledge query',
    apiPaths: ['/api/v1/knowledge/query'],
    operations: ['POST /api/v1/knowledge/query'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'simulation',
    label: 'Simulations and counterfactuals',
    apiPaths: ['/api/v1/simulations', '/api/v1/counterfactuals'],
    operations: ['POST /api/v1/simulations', 'POST /api/v1/counterfactuals'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'freezes',
    label: 'Freezes',
    apiPaths: [
      '/api/v1/freezes',
      '/api/v1/freezes/diff',
      '/api/v1/freezes/unpin',
      '/api/v1/freezes/{id}',
    ],
    operations: [
      'POST /api/v1/freezes',
      'GET /api/v1/freezes/diff',
      'POST /api/v1/freezes/unpin',
      'GET /api/v1/freezes/{id}',
    ],
    treatment: 'api-only',
    reason:
      'No console screen yet: creating, reading, diffing and unpinning freeze manifests is API-only. Distinct from repository freeze above.',
  },
  {
    id: 'garbage-collection',
    label: 'Garbage collection',
    apiPaths: [
      '/api/v1/gc/holds',
      '/api/v1/gc/holds/release',
      '/api/v1/gc/plan',
      '/api/v1/gc/sweep',
    ],
    operations: [
      'GET /api/v1/gc/holds',
      'POST /api/v1/gc/holds',
      'POST /api/v1/gc/holds/release',
      'GET /api/v1/gc/plan',
      'POST /api/v1/gc/sweep',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'storage',
    label: 'Storage, placements and tiering',
    apiPaths: [
      '/api/v1/storage/migrate',
      '/api/v1/storage/relocate',
      '/api/v1/storage/tiering/advice',
      '/api/v1/storage/tiering/plans',
      '/api/v1/placements',
    ],
    operations: [
      'POST /api/v1/storage/migrate',
      'POST /api/v1/storage/relocate',
      'GET /api/v1/storage/tiering/advice',
      'GET /api/v1/storage/tiering/plans',
      'POST /api/v1/storage/tiering/plans',
      'POST /api/v1/placements',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'migrations',
    label: 'Migrations',
    apiPaths: ['/api/v1/migrations/import', '/api/v1/migrations/inventory'],
    operations: [
      'POST /api/v1/migrations/import',
      'POST /api/v1/migrations/inventory',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'repair',
    label: 'Repair',
    apiPaths: ['/api/v1/repair'],
    operations: ['POST /api/v1/repair'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'scrub',
    label: 'Scrub',
    apiPaths: ['/api/v1/scrub'],
    operations: ['GET /api/v1/scrub'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'schemas',
    label: 'Schemas',
    apiPaths: [
      '/api/v1/schemas/build',
      '/api/v1/schemas/load',
      '/api/v1/schemas/register-iam',
    ],
    operations: [
      'POST /api/v1/schemas/build',
      'GET /api/v1/schemas/load',
      'POST /api/v1/schemas/register-iam',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'publishers-exchange',
    label: 'Publisher credential exchange',
    apiPaths: ['/api/v1/publishers/exchange'],
    operations: ['POST /api/v1/publishers/exchange'],
    treatment: 'api-only',
    reason:
      'API only by design: a publishing client exchanges its OIDC ID token for a short-lived credential; there is no browser screen for it.',
  },
  {
    id: 'advisories',
    label: 'Advisories',
    apiPaths: ['/api/v1/advisories/accept'],
    operations: ['POST /api/v1/advisories/accept'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'execution-receipts',
    label: 'Execution receipts',
    apiPaths: ['/api/v1/execution-receipts'],
    operations: ['POST /api/v1/execution-receipts'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'passports',
    label: 'Passports',
    apiPaths: ['/api/v1/passports/verify'],
    operations: ['POST /api/v1/passports/verify'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'playground',
    label: 'Playground',
    apiPaths: ['/api/v1/playground/evaluate'],
    operations: ['POST /api/v1/playground/evaluate'],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'mirror-metadata',
    label: 'Mirror metadata',
    apiPaths: ['/api/v1/mirror-metadata', '/api/v1/mirror-metadata/reset'],
    operations: [
      'GET /api/v1/mirror-metadata',
      'POST /api/v1/mirror-metadata/reset',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'reactions',
    label: 'Reactions, operations and reevaluations',
    apiPaths: [
      '/api/v1/reactions/intents',
      '/api/v1/operations/{id}',
      '/api/v1/reevaluations',
    ],
    operations: [
      'GET /api/v1/reactions/intents',
      'GET /api/v1/operations/{id}',
      'POST /api/v1/reevaluations',
    ],
    treatment: 'api-only',
    reason: 'No console screen yet.',
  },
  {
    id: 'mcp',
    label: 'MCP mirror and tools',
    apiPaths: ['/api/v1/mcp/mirror/descriptors', '/api/v1/mcp/tools'],
    operations: [
      'GET /api/v1/mcp/mirror/descriptors',
      'POST /api/v1/mcp/tools',
    ],
    treatment: 'api-only',
    reason:
      'API only by design: this surface is for MCP clients and agents, not a browser screen.',
  },
  {
    id: 'metrics',
    label: 'Metrics',
    apiPaths: ['/api/v1/metrics'],
    operations: ['GET /api/v1/metrics'],
    treatment: 'api-only',
    reason:
      'API only by design: scraped by monitoring systems, not presented as a console screen.',
  },
  {
    id: 'health',
    label: 'Health probes',
    apiPaths: ['/health', '/health/live', '/health/ready'],
    operations: ['GET /health', 'GET /health/live', 'GET /health/ready'],
    treatment: 'api-only',
    reason:
      'API only by design: liveness and readiness probes for the deployment, not a console screen.',
  },
];

/** How many areas sit in each treatment. */
export const countCoverageByTreatment = (
  areas: readonly CoverageArea[] = COVERAGE_MAP
): Record<CoverageTreatment, number> => {
  const counts: Record<CoverageTreatment, number> = {
    'in-console': 0,
    'api-only': 0,
    'requires-administration': 0,
  };
  for (const area of areas) {
    counts[area.treatment] += 1;
  }
  return counts;
};

/** The areas of one treatment, in map order. */
export const coverageByTreatment = (
  treatment: CoverageTreatment,
  areas: readonly CoverageArea[] = COVERAGE_MAP
): CoverageArea[] => areas.filter(area => area.treatment === treatment);

/** The signals an area's availability is resolved from. */
export interface CoverageAvailabilitySignals {
  administrativeCapability: AdministrativeCapability;
  deploymentFeatures: Readonly<
    Partial<
      Record<DeploymentFeature, DeploymentFeatureAvailability | 'pending'>
    >
  >;
}

/**
 * Whether one area may be opened under `signals`, said in the three
 * dimensions the map keeps apart: the screen exists (the treatment),
 * the installation offers it (the deployment feature), and the
 * account may use it (the admission or the service's in-place
 * decision). `cannot-open` carries the motive that closes it;
 * `unconfirmed` names what is still missing — a capabilities answer
 * in flight or unread, an admission not yet asked or not answered —
 * and says whether opening is still offered on that doubt (`invitable`,
 * the way a screen that mounts on doubt and declares its own state
 * where it opens may still be linked to, with the doubt declared).
 */
export type CoverageAvailability =
  | { kind: 'no-screen' }
  | { kind: 'can-open'; note?: string }
  | { kind: 'cannot-open'; note: string }
  | { kind: 'unconfirmed'; note: string; invitable: boolean };

/** Whether an entry may be opened for the current signals. */
export const resolveCoverageAvailability = (
  area: CoverageArea,
  signals: CoverageAvailabilitySignals
): CoverageAvailability => {
  if (area.treatment === 'api-only') {
    return { kind: 'no-screen' };
  }

  const feature = area.deploymentFeature;
  const featureLabel = feature ? DEPLOYMENT_FEATURE_LABELS[feature] : undefined;
  const verdict = feature
    ? (signals.deploymentFeatures[feature] ?? 'unknown')
    : undefined;
  if (verdict === 'unavailable') {
    return {
      kind: 'cannot-open',
      note: `Not offered by this deployment: ${featureLabel} is not declared in the capabilities answer. The screen exists in the console where a deployment offers it; there is nothing to open here.`,
    };
  }

  const notes: string[] = [];
  if (feature && verdict === 'available') {
    notes.push(`Offered by this deployment (${featureLabel}).`);
  }

  const access =
    area.access ??
    (area.treatment === 'requires-administration'
      ? 'administrative'
      : 'authenticated');
  if (access === 'administrative') {
    const capability = signals.administrativeCapability;
    if (capability === 'denied') {
      return {
        kind: 'cannot-open',
        note: 'Your account cannot open this: the service refused this principal for the administrative surface. Your session stays open.',
      };
    }
    if (capability === 'undetermined') {
      return {
        kind: 'unconfirmed',
        invitable: false,
        note: 'Whether your account may open this could not be checked: the service did not answer the administrative admission probe.',
      };
    }
    if (capability === 'unknown') {
      return {
        kind: 'unconfirmed',
        invitable: false,
        note: 'Whether your account may open this is still being checked (administrative admission).',
      };
    }
    notes.push('Your account is admitted to the administrative surface.');
  }
  if (access === 'server-decided') {
    notes.push(
      'The service decides each operation on this screen for your account; the client cannot know beforehand.'
    );
  }

  if (verdict === 'pending') {
    return {
      kind: 'unconfirmed',
      invitable: true,
      note: `Still checking whether this deployment offers ${featureLabel}: the capabilities answer has not arrived yet. The screen declares its own state where it opens.`,
    };
  }
  if (verdict === 'unknown') {
    return {
      kind: 'unconfirmed',
      invitable: true,
      note: `Whether this deployment offers ${featureLabel} could not be read: the capabilities answer did not arrive complete. The screen declares its own state where it opens.`,
    };
  }

  return notes.length > 0
    ? { kind: 'can-open', note: notes.join(' ') }
    : { kind: 'can-open' };
};
