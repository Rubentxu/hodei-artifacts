import { describe, expect, it } from 'vitest';

import { deploymentFeatureAvailability } from '../../lib/deploymentFeatures';

/**
 * A complete-looking capabilities answer of a deployment that wires
 * the catalog surface and —like every deployment today— offers no
 * token or profile operation at all.
 */
const completeWithoutFeatures = {
  formats: [],
  declared_formats: [],
  profiles: [
    {
      name: 'mcp-descriptor-registry',
      kind: 'descriptor_registry',
      dialect: 'mcp-registry-v0.1',
      served: true,
      accreditation: 'protocol_only',
      accredited_with_native_client: false,
      requires: [],
      note: 'a deployment profile, not user profile management',
    },
  ],
  deployment: {
    repository_creation: { available: true },
    catalog_search: { available: true },
  },
  actions: [
    {
      operation_id: 'get_capabilities',
      path: '/api/v1/capabilities',
      profile: 'tenant',
    },
    {
      operation_id: 'get_account_usage',
      path: '/api/v1/account/usage',
      profile: 'tenant',
    },
  ],
};

describe('deploymentFeatureAvailability', () => {
  it('reports a feature as unavailable when a complete answer does not declare it', () => {
    expect(
      deploymentFeatureAvailability(completeWithoutFeatures, 'tokenManagement')
    ).toBe('unavailable');
    expect(
      deploymentFeatureAvailability(
        completeWithoutFeatures,
        'profileManagement'
      )
    ).toBe('unavailable');
  });

  it('does not mistake the deployment profiles list for profile management', () => {
    // The fixture carries an `mcp-descriptor-registry` profile and
    // actions whose surface is `tenant`: neither is this feature.
    expect(
      deploymentFeatureAvailability(
        completeWithoutFeatures,
        'profileManagement'
      )
    ).toBe('unavailable');
  });

  it('reads an explicit deployment flag in both directions', () => {
    const offered = {
      ...completeWithoutFeatures,
      deployment: {
        ...completeWithoutFeatures.deployment,
        token_management: { available: true },
        profile_management: { available: false, reason: 'not wired' },
      },
    };
    expect(deploymentFeatureAvailability(offered, 'tokenManagement')).toBe(
      'available'
    );
    expect(deploymentFeatureAvailability(offered, 'profileManagement')).toBe(
      'unavailable'
    );
  });

  it('reads a served operation as proof even without a deployment flag', () => {
    const offered = {
      ...completeWithoutFeatures,
      actions: [
        ...completeWithoutFeatures.actions,
        {
          operation_id: 'list_api_tokens',
          path: '/api/v1/auth/tokens',
          profile: 'tenant',
        },
        {
          operation_id: 'get_my_profile',
          path: '/api/v1/account/profile',
          profile: 'tenant',
        },
      ],
    };
    expect(deploymentFeatureAvailability(offered, 'tokenManagement')).toBe(
      'available'
    );
    expect(deploymentFeatureAvailability(offered, 'profileManagement')).toBe(
      'available'
    );
  });

  it('lets a served operation win over a flag that says otherwise', () => {
    const inconsistent = {
      ...completeWithoutFeatures,
      deployment: {
        ...completeWithoutFeatures.deployment,
        token_management: { available: false },
      },
      actions: [
        {
          operation_id: 'revoke_token',
          path: '/api/v1/auth/tokens/{id}',
          profile: 'tenant',
        },
      ],
    };
    expect(deploymentFeatureAvailability(inconsistent, 'tokenManagement')).toBe(
      'available'
    );
  });

  it('answers unknown instead of guessing when there is no usable answer', () => {
    expect(deploymentFeatureAvailability(undefined, 'tokenManagement')).toBe(
      'unknown'
    );
    expect(deploymentFeatureAvailability(null, 'tokenManagement')).toBe(
      'unknown'
    );
    expect(deploymentFeatureAvailability('nope', 'tokenManagement')).toBe(
      'unknown'
    );
    // A partial payload with neither deployment nor actions is not
    // evidence about the feature: minimal test doubles look like this.
    expect(
      deploymentFeatureAvailability({ formats: [] }, 'tokenManagement')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability({ capabilities: [] }, 'profileManagement')
    ).toBe('unknown');
  });
});
