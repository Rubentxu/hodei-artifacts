/**
 * The console coverage map against the served contract and the router.
 *
 * The registry in `../../lib/coverageMap` is a statement the console
 * makes about itself, so it is checked against the two truths it must
 * not contradict:
 * - the served contract (`docs/openapi/served.json`, the same document
 *   the generated types are verified against): the union of the
 *   declared `apiPaths` must be exactly its set of paths, so an
 *   operation the contract adds without a map entry fails here
 *   instead of missing from the map in silence;
 * - the real router configuration: every linked entry must match a
 *   route whose leaf path is the link, so a screen that disappears
 *   fails instead of leaving a confident dead link.
 *
 * The specific declarations asserted below are the honest ones of
 * today: promotions and investigations are covered by the artifact
 * detail, trusted publishers are covered by the repository card,
 * repository configuration has no screen, MCP and metrics are
 * API-only by design, and administration requires the administrator
 * role.
 */

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { matchRoutes } from 'react-router-dom';
import { describe, expect, it } from 'vitest';

import { routeConfig } from '@/router';

import {
  COVERAGE_MAP,
  countCoverageByTreatment,
  resolveCoverageAvailability,
  type CoverageAvailabilitySignals,
} from '../../lib/coverageMap';

const servedOf = (): {
  paths: Record<string, Record<string, unknown>>;
} => {
  // The same document `check:api-types` verifies the generated types
  // against, at the same address relative to the frontend package.
  const servedPath = resolve(process.cwd(), '../docs/openapi/served.json');
  return JSON.parse(readFileSync(servedPath, 'utf8')) as {
    paths: Record<string, Record<string, unknown>>;
  };
};

const servedPathsOf = (): string[] => Object.keys(servedOf().paths).sort();

const servedOperationsOf = (): string[] => {
  const methods = ['get', 'post', 'put', 'patch', 'delete', 'head', 'options'];
  const operations: string[] = [];
  for (const [path, pathItem] of Object.entries(servedOf().paths)) {
    for (const method of methods) {
      if (method in pathItem)
        operations.push(`${method.toUpperCase()} ${path}`);
    }
  }
  return operations.sort();
};

const areaOf = (id: string) => {
  const area = COVERAGE_MAP.find(entry => entry.id === id);
  expect(area, `coverage area ${id} is declared`).toBeDefined();
  return area!;
};

describe('console coverage map', () => {
  it('partitions exactly the paths of the served contract', () => {
    const declared = COVERAGE_MAP.flatMap(area => area.apiPaths);
    // No path is declared twice: a path cannot be both covered and
    // API-only, and the map must not say so by repetition.
    expect(new Set(declared).size).toBe(declared.length);
    expect([...declared].sort()).toEqual(servedPathsOf());
  });

  it('gives every linked area a route that exists in the real router', () => {
    const linked = COVERAGE_MAP.filter(area => area.treatment !== 'api-only');
    expect(linked.length).toBeGreaterThan(0);
    for (const area of COVERAGE_MAP) {
      if (area.treatment === 'api-only') continue;
      const matches = matchRoutes(routeConfig, area.link);
      expect(matches, `${area.id} links to ${area.link}`).not.toBeNull();
      const leaf = matches![matches!.length - 1];
      expect(leaf.route.path).toBe(area.link);
    }
  });

  it('links nothing for an API-only area', () => {
    for (const area of COVERAGE_MAP) {
      if (area.treatment === 'api-only') {
        expect(area).not.toHaveProperty('link');
      } else {
        expect(area.link.length).toBeGreaterThan(0);
        expect(area.linkLabel.length).toBeGreaterThan(0);
      }
      expect(area.reason.length).toBeGreaterThan(0);
    }
  });

  it('declares the areas with a real screen as in the console', () => {
    expect(areaOf('repositories').treatment).toBe('in-console');
    expect(areaOf('search').treatment).toBe('in-console');
    expect(areaOf('promotions').treatment).toBe('in-console');
    expect(areaOf('investigations').treatment).toBe('in-console');
    expect(areaOf('account-usage').treatment).toBe('in-console');
    expect(areaOf('capabilities').treatment).toBe('in-console');
    expect(areaOf('trusted-publishers').treatment).toBe('in-console');

    const promotions = areaOf('promotions');
    if (promotions.treatment === 'api-only') throw new Error('unreachable');
    expect(promotions.link).toBe('/console/browse');

    // Trusted publishers live in the management section of the
    // repository card, on the Repositories screen.
    const trustedPublishers = areaOf('trusted-publishers');
    if (trustedPublishers.treatment === 'api-only') {
      throw new Error('unreachable');
    }
    expect(trustedPublishers.link).toBe('/console/repositories');
    expect(trustedPublishers.apiPaths).toEqual([
      '/api/v1/trusted-publishers/{repository}',
      '/api/v1/trusted-publishers/{repository}/{id}',
    ]);
  });

  it('declares the observability areas in the console, on the activity line', () => {
    // Repository configuration lives in the repository card since HSP-525.
    const catalogConfiguration = areaOf('catalog-configuration');
    expect(catalogConfiguration.treatment).toBe('in-console');
    if (catalogConfiguration.treatment !== 'in-console') {
      throw new Error('unreachable');
    }
    expect(catalogConfiguration.link).toBe('/console/repositories');
    // The exchange is the publishing client surface, not a screen:
    // management is in the console, the exchange stays API-only.
    expect(areaOf('publishers-exchange').treatment).toBe('api-only');
    expect(areaOf('publishers-exchange').apiPaths).toEqual([
      '/api/v1/publishers/exchange',
    ]);
    for (const id of ['audit', 'risk', 'runtime', 'observability']) {
      const area = areaOf(id);
      expect(area.treatment).toBe('in-console');
      if (area.treatment === 'api-only') throw new Error('unreachable');
      expect(area.link).toBe('/console/activity');
    }
  });

  it('names the API-only-by-design areas as such, instead of omitting them', () => {
    for (const id of ['mcp', 'metrics', 'health']) {
      const area = areaOf(id);
      expect(area.treatment).toBe('api-only');
      expect(area.reason).toContain('by design');
    }
  });

  it('declares administration and its gated screens as requiring administration', () => {
    expect(areaOf('administration').treatment).toBe('requires-administration');
    expect(areaOf('iam-policies').treatment).toBe('requires-administration');
    expect(areaOf('policy-studio').treatment).toBe('requires-administration');

    const administration = areaOf('administration');
    if (administration.treatment === 'api-only') throw new Error('unreachable');
    expect(administration.link).toBe('/admin');
    expect(administration.reason).toContain('administrator');

    // IAM evaluation is simulated in the Access Policies screen, under
    // the same administrative admission as the policy management above.
    const iamEvaluate = areaOf('iam-evaluate');
    expect(iamEvaluate.treatment).toBe('requires-administration');
    if (iamEvaluate.treatment === 'api-only') throw new Error('unreachable');
    expect(iamEvaluate.link).toBe('/settings/policies');
    expect(iamEvaluate.linkLabel).toBe('Open Access Policies');
    expect(iamEvaluate.apiPaths).toEqual(['/api/v1/iam/evaluate']);

    // Evaluating inline Cedar content and validating policy content
    // stay API-only: neither decides over the stored policies.
    expect(areaOf('policies').treatment).toBe('api-only');
  });

  it('partitions exactly the operations of the served contract, by method and route', () => {
    const declared = COVERAGE_MAP.flatMap(area => area.operations);
    expect(new Set(declared).size).toBe(declared.length);
    expect([...declared].sort()).toEqual(servedOperationsOf());
    // Every declared operation names a route its own area declares:
    // the method layer cannot drift from the path layer.
    for (const area of COVERAGE_MAP) {
      for (const operation of area.operations) {
        const path = operation.slice(operation.indexOf(' ') + 1);
        expect(area.apiPaths, `${area.id}: ${operation}`).toContain(path);
      }
    }
  });

  it('counts every area exactly once', () => {
    const counts = countCoverageByTreatment();
    const total =
      counts['in-console'] +
      counts['api-only'] +
      counts['requires-administration'];
    expect(total).toBe(COVERAGE_MAP.length);
    expect(new Set(COVERAGE_MAP.map(area => area.id)).size).toBe(
      COVERAGE_MAP.length
    );
  });
});

describe('coverage availability resolution', () => {
  const signalsWith = (
    overrides: Partial<CoverageAvailabilitySignals> = {}
  ): CoverageAvailabilitySignals => ({
    administrativeCapability: 'granted',
    deploymentFeatures: {
      investigations: 'available',
      trustedPublishers: 'available',
    },
    ...overrides,
  });

  it('closes an area its deployment does not offer, whatever the contract announces', () => {
    const investigations = areaOf('investigations');
    expect(
      resolveCoverageAvailability(
        investigations,
        signalsWith({
          deploymentFeatures: { investigations: 'unavailable' },
        })
      )
    ).toEqual({
      kind: 'cannot-open',
      note: expect.stringContaining('Not offered by this deployment'),
    });
    expect(resolveCoverageAvailability(investigations, signalsWith())).toEqual({
      kind: 'can-open',
      note: 'Offered by this deployment (Artifact investigations).',
    });
  });

  it('names what is still missing while the deployment declaration has not answered', () => {
    const publishers = areaOf('trusted-publishers');
    expect(
      resolveCoverageAvailability(
        publishers,
        signalsWith({
          deploymentFeatures: { trustedPublishers: 'pending' },
        })
      )
    ).toEqual({
      kind: 'unconfirmed',
      invitable: true,
      note: expect.stringContaining('capabilities answer has not arrived'),
    });
    expect(
      resolveCoverageAvailability(
        publishers,
        signalsWith({
          deploymentFeatures: { trustedPublishers: 'unknown' },
        })
      )
    ).toEqual({
      kind: 'unconfirmed',
      invitable: true,
      note: expect.stringContaining('could not be read'),
    });
  });

  it('closes the administration area for a refused account and names the missing check otherwise', () => {
    const administration = areaOf('administration');
    expect(
      resolveCoverageAvailability(
        administration,
        signalsWith({ administrativeCapability: 'denied' })
      ).kind
    ).toBe('cannot-open');
    expect(
      resolveCoverageAvailability(
        administration,
        signalsWith({ administrativeCapability: 'undetermined' })
      )
    ).toEqual({
      kind: 'unconfirmed',
      invitable: false,
      note: expect.stringContaining('did not answer'),
    });
    expect(
      resolveCoverageAvailability(
        administration,
        signalsWith({ administrativeCapability: 'unknown' })
      ).kind
    ).toBe('unconfirmed');
    expect(resolveCoverageAvailability(administration, signalsWith())).toEqual({
      kind: 'can-open',
      note: 'Your account is admitted to the administrative surface.',
    });
  });

  it('opens server-decided screens with the limit declared, even for a refused admission', () => {
    for (const id of ['iam-policies', 'iam-evaluate', 'policy-studio']) {
      expect(
        resolveCoverageAvailability(
          areaOf(id),
          signalsWith({ administrativeCapability: 'denied' })
        )
      ).toEqual({
        kind: 'can-open',
        note: 'The service decides each operation on this screen for your account; the client cannot know beforehand.',
      });
    }
  });

  it('gives API-only areas no screen to open', () => {
    expect(resolveCoverageAvailability(areaOf('mcp'), signalsWith())).toEqual({
      kind: 'no-screen',
    });
  });
});
