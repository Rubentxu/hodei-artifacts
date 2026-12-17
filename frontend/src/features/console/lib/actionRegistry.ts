/**
 * The single registry of console pages and actions.
 *
 * Every page a person can open and every action a person can ask
 * for is declared here, once: its stable id, its title, the words
 * that find it, its destination, and the requirement that governs
 * it. The command palette (Ctrl-K) reads this registry today; the
 * primary navigation already derives its four canonical areas and
 * its Profile / API Tokens links from it, and the WebMCP surface
 * (HSP-531) is to consume the same entries as tools — so a title,
 * a destination or a requirement changed here changes everywhere,
 * and no surface keeps a private copy to drift from the others.
 *
 * What this registry is not: it does not partition the served
 * contract. That statement belongs to `coverageMap`, which answers
 * where every API area lives in the console and is checked against
 * the served document. This registry answers the complementary
 * question — what can be opened or asked for, from where, under
 * which declared requirement — and is checked against the real
 * router: a test fails unless every routed entry resolves to a
 * leaf route that exists, so a destination that disappears fails
 * instead of leaving a confident dead entry.
 *
 * Requirements name the signal that decides, and only signals the
 * console really has:
 *
 * - `authenticated`: any signed-in principal may open the page.
 *   Operations on the page may still be refused by the service on
 *   each call; opening the page is not a promise about them.
 * - `deploymentFeature`: the deployment must declare the feature
 *   (`deploymentFeatures`). An `unavailable` verdict blocks; a
 *   `pending` verdict blocks while the gate itself waits; an
 *   `unknown` verdict does not block, mirroring `CapabilityRequired`,
 *   which mounts the page on doubt and lets its own notice carry
 *   the moment. The requirement label stays visible either way, so
 *   the palette never claims the deployment declared the feature
 *   when it has not said so.
 * - `administrative`: the principal must be admitted to the
 *   administrative surface (`administrativeCapability`, the same
 *   probe `AdministrativeRequired` gates with). Anything but
 *   `granted` blocks, with the reason the state gives: refused,
 *   or not checkable. The probe speaks for the surface through
 *   one served operation; the service remains the authority on
 *   every call, so `granted` here promises admission to the
 *   surface, never that an individual operation will succeed.
 * - `serverDecided`: the page opens for a signed-in principal and
 *   the service decides each operation in place, exactly as the
 *   screen's own buttons behave. The palette navigates to the
 *   surface and declares the limit in the entry's detail; it
 *   never claims a permission the client cannot know.
 *
 * An executable action with parameters of its own (an HSP-531
 * WebMCP read tool) declares `kind: 'command'` with its
 * `commandId` and, while its surface is a screen, the route that
 * hosts it; the palette navigates to that surface instead of
 * pretending to execute the operation, and the primary navigation
 * ignores command entries (only the four canonical pages carry a
 * `navArea`). The WebMCP surface derives its read tools from the
 * command entries alone, so a title, description or requirement
 * changed here changes there too.
 */

import type { AdministrativeCapability } from '@/shared/api/session';

import type {
  DeploymentFeature,
  DeploymentFeatureAvailability,
} from './deploymentFeatures';

/** The canonical navigation areas, as the header names them. */
export type CanonicalAreaId =
  | 'overview'
  | 'repositories'
  | 'artifacts'
  | 'administration';

/** What an entry asks of the principal or the deployment. */
export type ActionRequirement =
  | { kind: 'authenticated' }
  | { kind: 'deploymentFeature'; feature: DeploymentFeature }
  | { kind: 'administrative' }
  | { kind: 'serverDecided'; detail: string };

/** Where an entry goes: a route, or a named command on a surface. */
export type ActionDestination =
  | { kind: 'route'; to: string }
  | { kind: 'command'; commandId: string; to?: string };

/** One page or action of the console, declared once. */
export interface ConsoleAction {
  /** Stable slug; surfaces link to entries by it, never by title. */
  id: string;
  kind: 'page' | 'action';
  /** The name a person looks for it by, and the navigation label. */
  title: string;
  /** One honest sentence: what opening it reaches. */
  description: string;
  /** Extra words that find it, beyond title and description. */
  keywords: readonly string[];
  destination: ActionDestination;
  requirement: ActionRequirement;
  /**
   * When set, the primary navigation renders this entry as its
   * area. Only the four canonical pages carry one.
   */
  navArea?: CanonicalAreaId;
}

/** The signals availability is resolved from. */
export interface ActionAvailabilitySignals {
  administrativeCapability: AdministrativeCapability;
  deploymentFeatures: Readonly<
    Record<DeploymentFeature, DeploymentFeatureAvailability | 'pending'>
  >;
}

/** Whether an entry may be executed for the current signals. */
export type ActionAvailability =
  | { state: 'allowed' }
  | { state: 'blocked'; reason: string };

/** The route of an entry, when it has one. */
export const routeOf = (action: ConsoleAction): string | undefined =>
  action.destination.kind === 'route'
    ? action.destination.to
    : action.destination.to;

/** How the console names a deployment feature. */
export const DEPLOYMENT_FEATURE_LABELS: Record<DeploymentFeature, string> = {
  tokenManagement: 'API token management',
  profileManagement: 'Profile management',
  userManagement: 'User management',
  investigations: 'Artifact investigations',
  trustedPublishers: 'Trusted publishers',
};

/** The requirement of an entry, as a person reads it. */
export const requirementLabel = (requirement: ActionRequirement): string => {
  switch (requirement.kind) {
    case 'authenticated':
      return 'Available when signed in';
    case 'deploymentFeature':
      return `Requires ${DEPLOYMENT_FEATURE_LABELS[requirement.feature]}`;
    case 'administrative':
      return 'Requires administrator role';
    case 'serverDecided':
      return requirement.detail;
  }
};

/**
 * Whether an entry may be executed under `signals`.
 *
 * Blocked means blocked: the palette shows the lock and the
 * reason and never executes the entry. Allowed means the same
 * criterion the screens apply — the gate that would answer on
 * the page is the gate answered here, from the same signal.
 */
export const resolveActionAvailability = (
  action: ConsoleAction,
  signals: ActionAvailabilitySignals
): ActionAvailability => {
  switch (action.requirement.kind) {
    case 'authenticated':
    case 'serverDecided':
      return { state: 'allowed' };
    case 'deploymentFeature': {
      const availability =
        signals.deploymentFeatures[action.requirement.feature];
      if (availability === 'available' || availability === 'unknown') {
        return { state: 'allowed' };
      }
      if (availability === 'pending') {
        return {
          state: 'blocked',
          reason: 'Checking what this deployment offers…',
        };
      }
      return {
        state: 'blocked',
        reason: `Not available in this deployment (${DEPLOYMENT_FEATURE_LABELS[action.requirement.feature]} is not declared)`,
      };
    }
    case 'administrative': {
      if (signals.administrativeCapability === 'granted') {
        return { state: 'allowed' };
      }
      if (signals.administrativeCapability === 'undetermined') {
        return {
          state: 'blocked',
          reason: 'Administrator access could not be checked',
        };
      }
      return { state: 'blocked', reason: 'Requires administrator role' };
    }
  }
};

/** Folds text for matching: case and accents do not hide an entry. */
const fold = (value: string): string =>
  value
    .normalize('NFD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase()
    .trim()
    .replace(/\s+/g, ' ');

/** Whether any of `haystacks` contains the folded partial query. */
export const textMatchesQuery = (
  haystacks: readonly string[],
  query: string
): boolean => {
  const needle = fold(query);
  if (!needle) return true;
  return haystacks.some(haystack => fold(haystack).includes(needle));
};

/** Whether an entry is found by a partial query. */
export const actionMatchesQuery = (
  action: ConsoleAction,
  query: string
): boolean =>
  textMatchesQuery(
    [action.id, action.title, action.description, ...action.keywords],
    query
  );

/**
 * The entries a partial query finds, ranked by how their title
 * answers it: exact title first, then a title the query prefixes,
 * then a title containing it, then the rest — entries a
 * description or a keyword only mentions. Each tier keeps the
 * registry order, and an empty query returns the registry as
 * declared, so a query no title answers changes nothing.
 *
 * Ranking respects the palette groups (`page` / `action`, the
 * split the palette renders as Pages / Actions): the group holding
 * the best title tier among its matches goes first as a whole, and
 * tiers order the entries inside each group. A flat tier sort
 * interlaced kinds (tier 2 Actions around a tier 3 Page), and the
 * palette paints a group header per consecutive run, so the same
 * header repeated down the list. An exact title match still leads
 * the results: tier 0 is the best tier any group can hold, so its
 * group wins and the exact entry leads inside it. Groups tied on
 * their best tier keep the order their first match appears in.
 */
export const filterActions = (
  query: string,
  actions: readonly ConsoleAction[] = ACTION_REGISTRY
): ConsoleAction[] => {
  const matches = actions.filter(action => actionMatchesQuery(action, query));
  const needle = fold(query);
  if (!needle) return matches;
  const titleTier = (title: string): number => {
    const foldedTitle = fold(title);
    if (foldedTitle === needle) return 0;
    if (foldedTitle.startsWith(needle)) return 1;
    if (foldedTitle.includes(needle)) return 2;
    return 3;
  };
  const ranked = matches.map((action, index) => ({
    action,
    index,
    tier: titleTier(action.title),
  }));
  const bestTierByKind = new Map<ConsoleAction['kind'], number>();
  const firstIndexByKind = new Map<ConsoleAction['kind'], number>();
  for (const entry of ranked) {
    const kind = entry.action.kind;
    const best = bestTierByKind.get(kind);
    if (best === undefined || entry.tier < best) {
      bestTierByKind.set(kind, entry.tier);
    }
    if (!firstIndexByKind.has(kind)) {
      firstIndexByKind.set(kind, entry.index);
    }
  }
  const kindRank = new Map(
    [...bestTierByKind.keys()]
      .sort(
        (a, b) =>
          bestTierByKind.get(a)! - bestTierByKind.get(b)! ||
          firstIndexByKind.get(a)! - firstIndexByKind.get(b)!
      )
      .map((kind, rank) => [kind, rank])
  );
  // Array sort is stable: registry order survives inside a tier.
  return ranked
    .sort(
      (a, b) =>
        kindRank.get(a.action.kind)! - kindRank.get(b.action.kind)! ||
        a.tier - b.tier ||
        a.index - b.index
    )
    .map(entry => entry.action);
};

/**
 * Every page and action of the console, in reading order: the
 * open pages first, the gated pages next, then the actions that
 * live on those screens.
 */
export const ACTION_REGISTRY: readonly ConsoleAction[] = [
  {
    id: 'page.overview',
    kind: 'page',
    title: 'Overview',
    description: 'Console overview and the way into every area.',
    keywords: ['home', 'dashboard', 'start'],
    destination: { kind: 'route', to: '/' },
    requirement: { kind: 'authenticated' },
    navArea: 'overview',
  },
  {
    id: 'page.repositories',
    kind: 'page',
    title: 'Repositories',
    description:
      'List the repositories you may read, connect a client, and manage configuration, freezes and trusted publishers.',
    keywords: ['catalog', 'repos', 'repositories list'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: { kind: 'authenticated' },
    navArea: 'repositories',
  },
  {
    id: 'page.artifacts',
    kind: 'page',
    title: 'Artifacts',
    description: 'Search and browse the artifacts of the catalog.',
    keywords: ['browse', 'packages', 'catalog browser'],
    destination: { kind: 'route', to: '/console/browse' },
    requirement: { kind: 'authenticated' },
    navArea: 'artifacts',
  },
  {
    id: 'page.activity',
    kind: 'page',
    title: 'Activity',
    description:
      'Your account activity timeline: audit history with risk, runtime and usage joined when scoped from an artifact.',
    keywords: ['audit', 'history', 'timeline', 'events'],
    destination: { kind: 'route', to: '/console/activity' },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'page.usage',
    kind: 'page',
    title: 'Account usage',
    description: 'Usage and limits of your own account.',
    keywords: ['account', 'quota', 'limits'],
    destination: { kind: 'route', to: '/console/usage' },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'page.profile',
    kind: 'page',
    title: 'Profile',
    description:
      'Your profile, when this deployment offers profile management.',
    keywords: ['account', 'user profile'],
    destination: { kind: 'route', to: '/profile' },
    requirement: { kind: 'deploymentFeature', feature: 'profileManagement' },
  },
  {
    id: 'page.apiTokens',
    kind: 'page',
    title: 'API Tokens',
    description: 'Manage personal and programmatic API access tokens.',
    keywords: ['tokens', 'credentials', 'access tokens'],
    destination: { kind: 'route', to: '/settings/tokens' },
    requirement: { kind: 'deploymentFeature', feature: 'tokenManagement' },
  },
  {
    id: 'page.administration',
    kind: 'page',
    title: 'Administration',
    description:
      'Access Policies, Policy Studio and API Tokens, as this deployment offers them.',
    keywords: ['admin', 'administrative hub', 'manage'],
    destination: { kind: 'route', to: '/admin' },
    requirement: { kind: 'administrative' },
    navArea: 'administration',
  },
  {
    id: 'page.users',
    kind: 'page',
    title: 'User Management',
    description:
      'Manage system users, roles, and directory attributes, when this deployment offers user management.',
    keywords: ['users', 'identity', 'roles'],
    destination: { kind: 'route', to: '/admin/users' },
    requirement: { kind: 'deploymentFeature', feature: 'userManagement' },
  },
  {
    id: 'page.accessPolicies',
    kind: 'page',
    title: 'Access Policies',
    description: 'Review and manage authorization policies for repositories.',
    keywords: ['iam', 'policies', 'authorization'],
    destination: { kind: 'route', to: '/settings/policies' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may manage access policies',
    },
  },
  {
    id: 'page.policyStudio',
    kind: 'page',
    title: 'Policy Studio',
    description:
      'Edit, validate, simulate and activate the trust policy that decides promotions.',
    keywords: ['trust policy', 'studio', 'simulate', 'activate', 'validate'],
    destination: { kind: 'route', to: '/console/policy-studio' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may use the Policy Studio',
    },
  },
  {
    id: 'action.repository.create',
    kind: 'action',
    title: 'Create repository',
    description: 'Create a new repository in the catalog.',
    keywords: ['create', 'new repository', 'add repository'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may create repositories',
    },
  },
  {
    id: 'action.repository.freeze',
    kind: 'action',
    title: 'Freeze or unfreeze a repository',
    description: 'Declare or release a publication freeze on a repository.',
    keywords: ['freeze', 'unfreeze', 'lock', 'publication freeze'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may freeze a repository',
    },
  },
  {
    id: 'action.repository.configure',
    kind: 'action',
    title: 'Configure a repository',
    description: 'Read and change the declared configuration of a repository.',
    keywords: ['configuration', 'settings', 'admission', 'tags'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may change a configuration',
    },
  },
  {
    id: 'action.publisher.manage',
    kind: 'action',
    title: 'Manage trusted publishers',
    description: 'List, register and remove who may publish to a repository.',
    keywords: ['trusted publishers', 'oidc', 'publishing'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: {
      kind: 'deploymentFeature',
      feature: 'trustedPublishers',
    },
  },
  {
    id: 'action.client.connect',
    kind: 'action',
    title: 'Connect a client',
    description:
      'A client connection example per format, on the Repositories page.',
    keywords: ['connect', 'client', 'setup', 'connection example'],
    destination: { kind: 'route', to: '/console/repositories' },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'action.artifact.search',
    kind: 'action',
    title: 'Search artifacts',
    description:
      'Find artifacts by repository, package, version, digest or text.',
    keywords: ['find artifact', 'text search', 'search'],
    destination: {
      kind: 'command',
      commandId: 'artifact.search',
      to: '/console/browse',
    },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'action.artifact.promote',
    kind: 'action',
    title: 'Promote or revoke an artifact',
    description:
      'Promotion and revocation live in the detail of an artifact, reached from Artifacts.',
    keywords: ['promote', 'revoke', 'trusted channel', 'promotion'],
    destination: { kind: 'route', to: '/console/browse' },
    requirement: {
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may promote this artifact',
    },
  },
  {
    // Read-only commands (HSP-531): the WebMCP pilot registers an
    // entry as a tool only when it is a command gated by plain
    // authentication; the palette navigates to the hosting surface.
    id: 'action.artifact.detail',
    kind: 'action',
    title: 'View artifact detail',
    description:
      'View one artifact by repository and asset path: package coordinates, digest, size, lineage and trust as served.',
    keywords: ['artifact detail', 'package detail', 'view artifact', 'digest'],
    destination: {
      kind: 'command',
      commandId: 'artifact.detail',
      to: '/console/browse',
    },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'action.deployment.capabilities',
    kind: 'action',
    title: 'View deployment capabilities',
    description:
      'The deployment coverage matrix as served: per format and mode, served or unavailable, with its reported accreditation.',
    keywords: ['capabilities', 'coverage matrix', 'served', 'deployment'],
    destination: {
      kind: 'command',
      commandId: 'deployment.capabilities',
      to: '/console/repositories',
    },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'action.account.usage',
    kind: 'action',
    title: 'View account usage',
    description: 'View the usage and quota limits of your own account.',
    keywords: ['account usage', 'my usage', 'quota', 'limits'],
    destination: {
      kind: 'command',
      commandId: 'account.usage',
      to: '/console/usage',
    },
    requirement: { kind: 'authenticated' },
  },
  {
    id: 'action.artifact.usage',
    kind: 'action',
    title: 'View artifact usage',
    description:
      'The registered use of one exact artifact, by repository and digest.',
    keywords: ['artifact usage', 'registered use', 'digest usage'],
    destination: {
      kind: 'command',
      commandId: 'artifact.usage',
      to: '/console/activity',
    },
    requirement: { kind: 'authenticated' },
  },
];

/** The entry of one id, when the registry declares it. */
const byId = new Map(ACTION_REGISTRY.map(action => [action.id, action]));

export const actionById = (id: string): ConsoleAction | undefined =>
  byId.get(id);

/** The four canonical navigation entries, in navigation order. */
export const canonicalNavActions = (
  actions: readonly ConsoleAction[] = ACTION_REGISTRY
): (ConsoleAction & { navArea: CanonicalAreaId })[] =>
  actions.filter(
    (action): action is ConsoleAction & { navArea: CanonicalAreaId } =>
      action.navArea !== undefined
  );
