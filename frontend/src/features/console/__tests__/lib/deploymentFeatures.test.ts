import { describe, expect, it } from 'vitest';

import {
  deploymentFeatureAvailability,
  deploymentFeatureReason,
} from '../../lib/deploymentFeatures';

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

  it('lets an explicit deployment flag win over a served token operation', () => {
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
      'unavailable'
    );
  });

  it('answers unknown for a partial payload that carries no flag for the feature', () => {
    // A lone `deployment` record or a lone `actions` array is not a
    // complete answer: absence in a partial payload proves nothing,
    // so the gate keeps the previous behaviour (mount the page).
    expect(
      deploymentFeatureAvailability({ deployment: {} }, 'tokenManagement')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability({ deployment: {} }, 'profileManagement')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability({ actions: [] }, 'tokenManagement')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability({ actions: [] }, 'profileManagement')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability(
        { deployment: { repository_creation: { available: true } } },
        'tokenManagement'
      )
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability(
        {
          actions: [
            {
              operation_id: 'list_api_tokens',
              path: '/api/v1/auth/tokens',
              profile: 'tenant',
            },
          ],
        },
        'tokenManagement'
      )
    ).toBe('unknown');
  });

  it('lets an explicit flag decide even on a partial payload without actions', () => {
    expect(
      deploymentFeatureAvailability(
        { deployment: { token_management: { available: false } } },
        'tokenManagement'
      )
    ).toBe('unavailable');
    expect(
      deploymentFeatureAvailability(
        { deployment: { token_management: { available: true } } },
        'tokenManagement'
      )
    ).toBe('available');
    // The flag of the other feature does not decide this one.
    expect(
      deploymentFeatureAvailability(
        { deployment: { profile_management: { available: true } } },
        'tokenManagement'
      )
    ).toBe('unknown');
  });

  it('does not read token introspection as token management', () => {
    // Introspection checks a token; it does not manage tokens. A
    // singular `token` word without `tokens` or `management` proves
    // nothing, even in a complete answer with no flag.
    const introspectionOnly = {
      ...completeWithoutFeatures,
      actions: [
        {
          operation_id: 'token_introspection',
          path: '/api/v1/auth/token/introspect',
          profile: 'tenant',
        },
      ],
    };
    expect(
      deploymentFeatureAvailability(introspectionOnly, 'tokenManagement')
    ).toBe('unavailable');
  });

  it('does not match a feature name fused inside another word', () => {
    const fused = {
      ...completeWithoutFeatures,
      actions: [
        {
          operation_id: 'upload_profilepic',
          path: '/api/v1/account/profilepic',
          profile: 'tenant',
        },
      ],
    };
    expect(deploymentFeatureAvailability(fused, 'profileManagement')).toBe(
      'unavailable'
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

  it('reads the investigations and trusted publishers flags in both directions', () => {
    const wired = {
      deployment: {
        investigations: { available: true },
        trusted_publishers: {
          available: false,
          reason: 'trusted publishers are not configured in this deployment',
        },
      },
    };
    expect(deploymentFeatureAvailability(wired, 'investigations')).toBe(
      'available'
    );
    expect(deploymentFeatureAvailability(wired, 'trustedPublishers')).toBe(
      'unavailable'
    );
    expect(deploymentFeatureReason(wired, 'trustedPublishers')).toBe(
      'trusted publishers are not configured in this deployment'
    );
    expect(deploymentFeatureReason(wired, 'investigations')).toBeUndefined();
  });

  it('answers unknown for investigations and publishers on an older or partial answer', () => {
    // A deployment that predates these flags says nothing about them:
    // absence in a partial answer proves neither presence nor absence.
    expect(
      deploymentFeatureAvailability({ deployment: {} }, 'investigations')
    ).toBe('unknown');
    expect(
      deploymentFeatureAvailability({ formats: [] }, 'trustedPublishers')
    ).toBe('unknown');
    expect(
      deploymentFeatureReason(undefined, 'investigations')
    ).toBeUndefined();
  });

  it('reads a served investigation or publisher operation as proof', () => {
    const offered = {
      ...completeWithoutFeatures,
      actions: [
        {
          operation_id: 'investigate_artifact',
          path: '/api/v1/investigations',
          profile: 'tenant',
        },
        {
          operation_id: 'list_trusted_publishers',
          path: '/api/v1/trusted-publishers/{repository}',
          profile: 'tenant',
        },
      ],
    };
    expect(deploymentFeatureAvailability(offered, 'investigations')).toBe(
      'available'
    );
    expect(deploymentFeatureAvailability(offered, 'trustedPublishers')).toBe(
      'available'
    );
  });

  it('lets an explicit disabled flag win over a served operation', () => {
    const inconsistent = {
      deployment: {
        investigations: { available: false },
        trusted_publishers: { available: false },
      },
      actions: [
        {
          operation_id: 'investigate_artifact',
          path: '/api/v1/investigations',
          profile: 'tenant',
        },
        {
          operation_id: 'list_trusted_publishers',
          path: '/api/v1/trusted-publishers/{repository}',
          profile: 'tenant',
        },
      ],
    };
    expect(deploymentFeatureAvailability(inconsistent, 'investigations')).toBe(
      'unavailable'
    );
    expect(
      deploymentFeatureAvailability(inconsistent, 'trustedPublishers')
    ).toBe('unavailable');
  });

  it('reports user management by flag, by served operation, and by absence', () => {
    // No flag and no operation in a complete answer: unavailable,
    // like every deployment today, which serves no user operation.
    expect(
      deploymentFeatureAvailability(completeWithoutFeatures, 'userManagement')
    ).toBe('unavailable');

    const flagged = {
      deployment: { user_management: { available: true } },
      actions: [],
    };
    expect(deploymentFeatureAvailability(flagged, 'userManagement')).toBe(
      'available'
    );

    // An explicit disabled flag wins over a served user operation:
    // the contract announcing the operation does not switch it on.
    const disabledButServed = {
      deployment: { user_management: { available: false } },
      actions: [
        {
          operation_id: 'list_users',
          path: '/api/v1/users',
          profile: 'tenant',
        },
      ],
    };
    expect(
      deploymentFeatureAvailability(disabledButServed, 'userManagement')
    ).toBe('unavailable');

    const served = {
      deployment: {},
      actions: disabledButServed.actions,
    };
    expect(deploymentFeatureAvailability(served, 'userManagement')).toBe(
      'available'
    );

    // A partial answer with neither flag nor actions proves nothing.
    expect(
      deploymentFeatureAvailability({ deployment: {} }, 'userManagement')
    ).toBe('unknown');
  });
});
