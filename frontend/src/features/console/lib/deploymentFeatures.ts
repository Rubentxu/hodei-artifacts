/**
 * Deployment-declared feature availability, read out of the answer of
 * `GET /api/v1/capabilities` and nothing else.
 *
 * Some console surfaces exist only in deployments that offer the
 * underlying operation (API token management, profile management,
 * user management).
 * The pages behind them say so honestly today, but a page that can
 * only be reached by typing its address and then refuses to do
 * anything is dead weight in the console. So the routing is governed
 * here: a feature the deployment does not declare is not reachable
 * as a page, by direct address or by link.
 *
 * Two declarations in the capabilities answer can prove a feature:
 *
 * - an explicit `deployment` flag for the feature
 *   (`token_management` / `profile_management`, available or not), and
 * - an operation in `actions` — the list of every operation of the
 *   served contract — whose `operation_id` or `path` names the
 *   feature.
 *
 * An explicit flag decides on its own: when the deployment declares
 * the feature either way, that declaration mandates over whatever
 * the actions heuristic might add — `available: false` stays
 * `unavailable` even if some operation mentions tokens.
 *
 * Without a flag for the feature, absence is only believable from a
 * complete answer, which means both keys present: a `deployment`
 * record *and* an `actions` array. When such an answer declares
 * neither flag nor operation, the feature is `unavailable` in this
 * deployment. When the answer is absent or partial (still loading,
 * failed, or only one of the two keys present), a partial payload
 * without a flag for the feature is `unknown`: the caller keeps the
 * previous behaviour instead of guessing, because the console must
 * not break because the capabilities call did.
 *
 * The `profiles` list of the answer is deliberately not consulted:
 * those are deployment profiles of other kinds (for example the MCP
 * descriptor registry), and a name collision there would invent a
 * profile-management feature that no page backs.
 */

export type DeploymentFeature =
  | 'tokenManagement'
  | 'profileManagement'
  | 'userManagement'
  | 'investigations'
  | 'trustedPublishers';

export type DeploymentFeatureAvailability =
  | 'available'
  | 'unavailable'
  | 'unknown';

/** Deployment flag keys that name each feature, present and future spellings. */
const DEPLOYMENT_KEYS: Record<DeploymentFeature, readonly string[]> = {
  tokenManagement: [
    'token_management',
    'api_token_management',
    'api_tokens',
    'tokens',
  ],
  profileManagement: ['profile_management', 'user_profile', 'profile'],
  userManagement: ['user_management', 'userManagement'],
  investigations: ['investigations', 'investigation'],
  trustedPublishers: ['trusted_publishers', 'trusted_publisher', 'publishers'],
};

/**
 * Words of an operation identity or path, split on every
 * non-alphanumeric separator (`_`, `-`, `/`, ...) and on camelCase
 * boundaries. Matching works on these whole words —never on bare
 * substrings— so `profilepic` is not `profile`, and a path segment
 * is a word of its own. Only `operation_id` and `path` are matched:
 * the `profile` field of an action names the surface
 * (`admin`/`tenant`/`public`), not this feature, and matching it
 * would mark every tenant operation as profile management.
 */
const wordsOf = (value: string): string[] =>
  value
    .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
    .replace(/([A-Z]+)([A-Z][a-z])/g, '$1 $2')
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);

/**
 * Whether one identity string names the feature as a management
 * operation. Profile management is the whole word `profile`.
 * Token management needs the plural `tokens`, or the pair
 * `token` + `management` (`token_management`, a `token-management`
 * segment): a singular `token` alone —`token_introspection`, an
 * auth endpoint— checks or carries a token but does not manage
 * tokens, so it proves nothing.
 */
const identityDeclaresFeature = (
  identity: string,
  feature: DeploymentFeature
): boolean => {
  const words = wordsOf(identity);
  if (feature === 'profileManagement') {
    return words.includes('profile');
  }
  if (feature === 'userManagement') {
    return (
      words.includes('users') ||
      (words.includes('user') && words.includes('management'))
    );
  }
  if (feature === 'investigations') {
    return words.includes('investigations') || words.includes('investigation');
  }
  if (feature === 'trustedPublishers') {
    return words.includes('trusted') && words.includes('publishers');
  }
  return (
    words.includes('tokens') ||
    (words.includes('token') && words.includes('management'))
  );
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const deploymentDeclares = (
  deployment: unknown,
  feature: DeploymentFeature
): boolean | undefined => {
  if (!isRecord(deployment)) {
    return undefined;
  }
  for (const key of DEPLOYMENT_KEYS[feature]) {
    const flag = deployment[key];
    if (isRecord(flag) && typeof flag.available === 'boolean') {
      return flag.available;
    }
    if (typeof flag === 'boolean') {
      return flag;
    }
  }
  return undefined;
};

const actionsDeclare = (
  actions: unknown,
  feature: DeploymentFeature
): boolean => {
  if (!Array.isArray(actions)) {
    return false;
  }
  for (const action of actions) {
    if (!isRecord(action)) {
      continue;
    }
    // Each identity string is judged on its own words, so a
    // `token` in the operation_id cannot borrow a `management`
    // from the path (or the other way round).
    const identities = [action.operation_id, action.path].filter(
      (value): value is string => typeof value === 'string'
    );
    if (
      identities.some(identity => identityDeclaresFeature(identity, feature))
    ) {
      return true;
    }
  }
  return false;
};

/**
 * Whether this deployment declares `feature`, from one capabilities
 * answer. An explicit deployment flag for the feature mandates
 * over the actions heuristic. Without such a flag, an operation
 * the contract serves proves the feature —but only a complete
 * answer (both `deployment` and `actions` present) may declare
 * the feature `unavailable` by absence; anything partial without
 * a flag is `unknown`.
 */
export const deploymentFeatureAvailability = (
  capabilities: unknown,
  feature: DeploymentFeature
): DeploymentFeatureAvailability => {
  if (!isRecord(capabilities)) {
    return 'unknown';
  }
  const declared = deploymentDeclares(capabilities.deployment, feature);
  if (declared !== undefined) {
    return declared ? 'available' : 'unavailable';
  }
  const looksComplete =
    isRecord(capabilities.deployment) && Array.isArray(capabilities.actions);
  if (!looksComplete) {
    return 'unknown';
  }
  if (actionsDeclare(capabilities.actions, feature)) {
    return 'available';
  }
  return 'unavailable';
};

/**
 * Why the deployment declares `feature` unavailable, when it declares
 * a reason. Only an explicit deployment flag carries one; without a
 * flag there is nothing of the feature's own to quote, and the caller
 * says the motive in its own words instead of inventing one.
 */
export const deploymentFeatureReason = (
  capabilities: unknown,
  feature: DeploymentFeature
): string | undefined => {
  if (!isRecord(capabilities) || !isRecord(capabilities.deployment)) {
    return undefined;
  }
  for (const key of DEPLOYMENT_KEYS[feature]) {
    const flag = capabilities.deployment[key];
    if (isRecord(flag) && flag.available === false) {
      const reason = flag.reason;
      if (typeof reason === 'string' && reason.trim() !== '') return reason;
    }
  }
  return undefined;
};
