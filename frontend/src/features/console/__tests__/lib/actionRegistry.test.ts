/**
 * The single action registry against the real router and the
 * availability signals.
 *
 * The registry in `../../lib/actionRegistry` is the one definition
 * the palette, the primary navigation and (after HSP-531) the
 * WebMCP tools consume, so it is checked against the truths it
 * must not contradict:
 * - every routed entry resolves to a leaf route of the real router
 *   configuration, in the manner `coverageMap.test` checks linked
 *   areas — a page that disappears fails here instead of leaving
 *   a confident dead entry that two surfaces would share;
 * - ids are unique and titles are declared once: the canonical
 *   navigation derived from the registry is exactly the four
 *   areas the header has always rendered;
 * - availability resolves from the real signals only: an
 *   administrative refusal blocks with its reason, a deployment
 *   that does not declare a feature blocks with its reason, and
 *   doubt behaves as the screens behave (the capability gate
 *   waits, the deployment gate mounts on `unknown`), never as an
 *   invented permission.
 */

import { matchRoutes } from 'react-router-dom';
import { describe, expect, it } from 'vitest';

import { routeConfig } from '@/router';

import {
  ACTION_REGISTRY,
  actionById,
  canonicalNavActions,
  filterActions,
  requirementLabel,
  resolveActionAvailability,
  routeOf,
  type ActionAvailabilitySignals,
  type ConsoleAction,
} from '../../lib/actionRegistry';

const signalsWith = (
  overrides: Partial<ActionAvailabilitySignals> = {}
): ActionAvailabilitySignals => ({
  administrativeCapability: 'granted',
  deploymentFeatures: {
    tokenManagement: 'available',
    profileManagement: 'available',
    userManagement: 'available',
    investigations: 'available',
    trustedPublishers: 'available',
  },
  ...overrides,
});

const actionOf = (id: string): ConsoleAction => {
  const action = actionById(id);
  expect(action, `action ${id} is declared`).toBeDefined();
  return action!;
};

describe('console action registry', () => {
  it('gives every entry with a route a leaf route that exists in the real router', () => {
    const routed = ACTION_REGISTRY.filter(
      action => action.destination.kind === 'route'
    );
    expect(routed.length).toBeGreaterThan(0);
    for (const action of ACTION_REGISTRY) {
      const to = routeOf(action);
      if (!to) continue;
      const matches = matchRoutes(routeConfig, to);
      expect(matches, `${action.id} routes to ${to}`).not.toBeNull();
      const leaf = matches![matches!.length - 1];
      expect(leaf.route.path).toBe(to);
    }
    // Command entries (HSP-531) name their executor and host on a
    // real route: the palette navigates to that surface instead of
    // pretending to execute, and the loop above has just checked
    // that every such host resolves to the router's own leaf. The
    // pilot's commands are reads gated by plain authentication.
    const commands = ACTION_REGISTRY.filter(
      action => action.destination.kind === 'command'
    );
    expect(commands.map(action => action.id)).toEqual([
      'action.artifact.search',
      'action.artifact.detail',
      'action.deployment.capabilities',
      'action.account.usage',
      'action.artifact.usage',
    ]);
    for (const action of commands) {
      if (action.destination.kind !== 'command') continue;
      expect(action.destination.commandId.length).toBeGreaterThan(0);
      expect(action.destination.to).toBeDefined();
      expect(action.requirement).toEqual({ kind: 'authenticated' });
      expect(action.navArea).toBeUndefined();
    }
  });

  it('declares every id and title once, with search words', () => {
    expect(new Set(ACTION_REGISTRY.map(action => action.id)).size).toBe(
      ACTION_REGISTRY.length
    );
    for (const action of ACTION_REGISTRY) {
      expect(action.title.length).toBeGreaterThan(0);
      expect(action.description.length).toBeGreaterThan(0);
      expect(action.keywords.length).toBeGreaterThan(0);
    }
  });

  it('derives exactly the four canonical navigation areas', () => {
    expect(canonicalNavActions().map(action => action.title)).toEqual([
      'Overview',
      'Repositories',
      'Artifacts',
      'Administration',
    ]);
    expect(canonicalNavActions().map(routeOf)).toEqual([
      '/',
      '/console/repositories',
      '/console/browse',
      '/admin',
    ]);
  });

  it('declares the gated pages with the requirement their gate enforces', () => {
    expect(actionOf('page.administration').requirement).toEqual({
      kind: 'administrative',
    });
    expect(actionOf('page.users').requirement).toEqual({
      kind: 'deploymentFeature',
      feature: 'userManagement',
    });
    // Access Policies and Policy Studio open for any signed-in
    // principal and are decided in place by the service — the same
    // behaviour their screens have — so a principal the service
    // admits to IAM without general administration is never told by
    // the palette that the door is closed before trying it.
    expect(actionOf('page.accessPolicies').requirement).toEqual({
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may manage access policies',
    });
    expect(actionOf('page.policyStudio').requirement).toEqual({
      kind: 'serverDecided',
      detail:
        'The service decides whether this principal may use the Policy Studio',
    });
    expect(actionOf('page.apiTokens').requirement).toEqual({
      kind: 'deploymentFeature',
      feature: 'tokenManagement',
    });
    expect(actionOf('page.profile').requirement).toEqual({
      kind: 'deploymentFeature',
      feature: 'profileManagement',
    });
    expect(actionOf('page.overview').requirement).toEqual({
      kind: 'authenticated',
    });
  });

  it('blocks an administrative entry the service refused, with its reason', () => {
    const administration = actionOf('page.administration');
    expect(
      resolveActionAvailability(
        administration,
        signalsWith({ administrativeCapability: 'denied' })
      )
    ).toEqual({ state: 'blocked', reason: 'Requires administrator role' });
    expect(
      resolveActionAvailability(
        administration,
        signalsWith({ administrativeCapability: 'undetermined' })
      )
    ).toEqual({
      state: 'blocked',
      reason: 'Administrator access could not be checked',
    });
    expect(
      resolveActionAvailability(
        administration,
        signalsWith({ administrativeCapability: 'unknown' })
      )
    ).toEqual({ state: 'blocked', reason: 'Requires administrator role' });
    expect(resolveActionAvailability(administration, signalsWith())).toEqual({
      state: 'allowed',
    });
  });

  it('blocks a feature the deployment does not declare, and waits while pending', () => {
    const tokens = actionOf('page.apiTokens');
    expect(
      resolveActionAvailability(
        tokens,
        signalsWith({
          deploymentFeatures: {
            tokenManagement: 'unavailable',
            profileManagement: 'available',
            userManagement: 'available',
            investigations: 'available',
            trustedPublishers: 'available',
          },
        })
      )
    ).toEqual({
      state: 'blocked',
      reason:
        'Not available in this deployment (API token management is not declared)',
    });
    expect(
      resolveActionAvailability(
        tokens,
        signalsWith({
          deploymentFeatures: {
            tokenManagement: 'pending',
            profileManagement: 'available',
            userManagement: 'available',
            investigations: 'available',
            trustedPublishers: 'available',
          },
        })
      ).state
    ).toBe('blocked');
    // Doubt mounts the page behind CapabilityRequired: the palette
    // does not block on `unknown`, and does not claim the feature
    // either — its label keeps saying what is required.
    expect(
      resolveActionAvailability(
        tokens,
        signalsWith({
          deploymentFeatures: {
            tokenManagement: 'unknown',
            profileManagement: 'available',
            userManagement: 'available',
            investigations: 'available',
            trustedPublishers: 'available',
          },
        })
      )
    ).toEqual({ state: 'allowed' });
    expect(requirementLabel(tokens.requirement)).toBe(
      'Requires API token management'
    );
  });

  it('blocks user management and trusted publishers when the deployment does not declare them', () => {
    const users = actionOf('page.users');
    expect(
      resolveActionAvailability(
        users,
        signalsWith({
          deploymentFeatures: {
            tokenManagement: 'available',
            profileManagement: 'available',
            userManagement: 'unavailable',
            investigations: 'available',
            trustedPublishers: 'available',
          },
        })
      )
    ).toEqual({
      state: 'blocked',
      reason:
        'Not available in this deployment (User management is not declared)',
    });

    const publishers = actionOf('action.publisher.manage');
    expect(publishers.requirement).toEqual({
      kind: 'deploymentFeature',
      feature: 'trustedPublishers',
    });
    expect(
      resolveActionAvailability(
        publishers,
        signalsWith({
          deploymentFeatures: {
            tokenManagement: 'available',
            profileManagement: 'available',
            userManagement: 'available',
            investigations: 'available',
            trustedPublishers: 'unavailable',
          },
        })
      ).state
    ).toBe('blocked');
    expect(resolveActionAvailability(publishers, signalsWith())).toEqual({
      state: 'allowed',
    });
  });

  it('never blocks a server-decided action on a client signal, and declares the limit', () => {
    const freeze = actionOf('action.repository.freeze');
    expect(freeze.requirement.kind).toBe('serverDecided');
    const deniedSignals = signalsWith({
      administrativeCapability: 'denied',
      deploymentFeatures: {
        tokenManagement: 'unavailable',
        profileManagement: 'unavailable',
        userManagement: 'unavailable',
        investigations: 'available',
        trustedPublishers: 'available',
      },
    });
    expect(resolveActionAvailability(freeze, deniedSignals)).toEqual({
      state: 'allowed',
    });
    expect(requirementLabel(freeze.requirement)).toContain('service decides');

    const create = actionOf('action.repository.create');
    if (create.requirement.kind !== 'serverDecided') {
      throw new Error('unreachable');
    }
    expect(create.requirement.detail).toContain('create repositories');
  });

  it('finds entries by partial title, keyword and description text', () => {
    expect(filterActions('freez').map(action => action.id)).toContain(
      'action.repository.freeze'
    );
    expect(filterActions('FREEZE').map(action => action.id)).toContain(
      'action.repository.freeze'
    );
    expect(filterActions('administr').map(action => action.id)).toContain(
      'page.administration'
    );
    expect(filterActions('tok').map(action => action.id)).toContain(
      'page.apiTokens'
    );
    // An empty query is the unfiltered registry, gated included.
    expect(filterActions('')).toHaveLength(ACTION_REGISTRY.length);
    expect(filterActions('no-such-page-xyz')).toEqual([]);
  });

  it('keeps each kind in one contiguous group when a query interlaces kinds', () => {
    // 'trusted' interlaced under flat tier ranking: Manage trusted
    // publishers (Actions, title contains), Repositories (Pages, only
    // its description mentions trusted publishers), Promote or revoke
    // an artifact (Actions, keyword). The palette paints group headers
    // by consecutive runs, so Actions appeared twice. Groups now rank
    // as wholes — the group holding the best title tier wins (Actions
    // tiers 2,3 beat Pages tier 3) — and tiers order inside a group.
    const trusted = filterActions('trusted');
    expect(trusted.map(action => action.id)).toEqual([
      'action.publisher.manage',
      'action.artifact.promote',
      'page.repositories',
    ]);

    // 'account' interlaced the other way: Account usage (Pages, title
    // prefixed), View account usage (Actions, title contains), then
    // Activity and Profile (Pages, mentioned only). Pages hold the
    // best tier (1), so the whole Pages group goes first, ahead of
    // the single Actions entry.
    expect(filterActions('account').map(action => action.id)).toEqual([
      'page.usage',
      'page.activity',
      'page.profile',
      'action.account.usage',
    ]);

    // No real query may interlace: each kind forms a single run, so
    // the palette paints each group header at most once.
    for (const query of [
      'trusted',
      'repos',
      'account',
      'usage',
      'artifact',
      'a',
      'e',
    ]) {
      const kinds = filterActions(query).map(action => action.kind);
      const runs = kinds.filter(
        (kind, index) => index === 0 || kind !== kinds[index - 1]
      );
      expect(new Set(runs).size, `query ${query}`).toBe(runs.length);
    }
  });

  it('still ranks an exact title match first under group ranking', () => {
    // 'account usage' is exactly the Account usage page title (tier
    // 0): its group wins on that tier, and inside the group the
    // exact entry leads, so it stays the first highlighted result.
    const exact = filterActions('account usage');
    expect(exact.map(action => action.id)).toEqual([
      'page.usage',
      'action.account.usage',
    ]);
    expect(exact[0].title).toBe('Account usage');
  });
});
