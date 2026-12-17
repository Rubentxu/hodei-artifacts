/**
 * Deployment-declared feature availability, read out of the answer of
 * `GET /api/v1/capabilities` and nothing else.
 *
 * Some console surfaces exist only in deployments that offer the
 * underlying operation (API token management, profile management).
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
 * When a complete-looking answer declares neither, the feature is
 * `unavailable` in this deployment. When the answer is absent or
 * does not look like a capabilities answer at all (still loading,
 * failed, or a partial payload), the verdict is `unknown` and the
 * caller keeps the previous behaviour instead of guessing: the
 * console must not break because the capabilities call did.
 *
 * The `profiles` list of the answer is deliberately not consulted:
 * those are deployment profiles of other kinds (for example the MCP
 * descriptor registry), and a name collision there would invent a
 * profile-management feature that no page backs.
 */

export type DeploymentFeature = 'tokenManagement' | 'profileManagement';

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
};

/**
 * Substrings that name the feature in an operation identity or path.
 * Only `operation_id` and `path` are matched: the `profile` field of
 * an action names the surface (`admin`/`tenant`/`public`), not this
 * feature, and matching it would mark every tenant operation as
 * profile management.
 */
const ACTION_MARKERS: Record<DeploymentFeature, readonly string[]> = {
  tokenManagement: ['token'],
  profileManagement: ['profile'],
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
  const markers = ACTION_MARKERS[feature];
  for (const action of actions) {
    if (!isRecord(action)) {
      continue;
    }
    const identity = [action.operation_id, action.path]
      .filter((value): value is string => typeof value === 'string')
      .join(' ')
      .toLowerCase();
    if (markers.some(marker => identity.includes(marker))) {
      return true;
    }
  }
  return false;
};

/**
 * Whether this deployment declares `feature`, from one capabilities
 * answer. An operation the contract serves proves the feature even
 * when no deployment flag spells it; an explicit absent flag is
 * only believed when no operation backs the feature either.
 */
export const deploymentFeatureAvailability = (
  capabilities: unknown,
  feature: DeploymentFeature
): DeploymentFeatureAvailability => {
  if (!isRecord(capabilities)) {
    return 'unknown';
  }
  const looksComplete =
    isRecord(capabilities.deployment) || Array.isArray(capabilities.actions);
  if (!looksComplete) {
    return 'unknown';
  }
  if (actionsDeclare(capabilities.actions, feature)) {
    return 'available';
  }
  const declared = deploymentDeclares(capabilities.deployment, feature);
  if (declared !== undefined) {
    return declared ? 'available' : 'unavailable';
  }
  return 'unavailable';
};
