/**
 * Narrow-width layout of the console, measured in a real browser.
 *
 * The API answers are fulfilled here with fixed payloads carrying the
 * long values that broke the layout (a Raw digest that is also the
 * version, a long artifact HRN): what is measured is the rendered
 * document — its scroll width against the viewport, and whether
 * Logout and the navigation tabs stay reachable — not the service.
 * The service itself is covered by the seeded lane beside this spec.
 */

import { expect, test, type Page } from '@playwright/test';

const DIGEST_VALUE = 'b'.repeat(64);
const DIGEST = `sha256:${DIGEST_VALUE}`;
const ARTIFACT_HRN = `hrn:hodei:artifacts:eu:acme:artifact/libs/sha256-${DIGEST_VALUE}`;
const LONG_NAME = 'a-very-long-package-name-that-keeps-going-and-going';

const rawHit = {
  repository: 'libs',
  format: 'raw',
  asset_path: `some/very/long/${'path'.repeat(16)}/${DIGEST_VALUE}`,
  package_name: LONG_NAME,
  package_version: DIGEST_VALUE,
  digest: { algorithm: 'sha256', value: DIGEST_VALUE },
  size_bytes: 2048,
  trust_state: 'trusted',
  updated_at: '2026-11-17T00:00:00Z',
};

const normalHit = {
  repository: 'libs',
  format: 'pypi',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
  size_bytes: 2048,
  trust_state: 'trusted',
  updated_at: '2026-11-17T00:00:00Z',
};

const auditEvent = {
  event_id: 'evt-1',
  actor: 'alice',
  tenant: 'acct-alpha',
  correlation_id: 'corr-1',
  occurred_at: '2026-12-01T10:00:00Z',
  action: 'artifact.promote',
  resource: 'hrn:hodei:artifacts:eu:acme:repository/libs',
  digest: DIGEST,
  result: 'allowed',
  delivery_state: 'delivered',
  attempts: 1,
  last_error: null,
  delivered_at: '2026-12-01T10:00:05Z',
};

const riskView = {
  account: 'acct-alpha',
  artifact_hrn: ARTIFACT_HRN,
  version: '1',
  generated_at: '2026-12-05T09:00:00Z',
  dependency: {
    state: 'measured',
    criticals: 2,
    reaching: 5,
    critical_known: 2,
    advisories: [],
    ledger_version: 7,
    coverage: 'complete',
    coverage_missing: [],
  },
  code_reachability: {
    state: 'unknown',
    coverage: 'unmeasured',
    coverage_missing: [],
  },
  exposure: {
    state: 'unknown',
    observed: null,
    coverage: 'unmeasured',
    coverage_missing: [],
  },
  reasons: [{ dimension: 'dependency', detail: 'Two criticals reach it' }],
};

const runtimeView = {
  account: 'acct-alpha',
  artifact_hrn: ARTIFACT_HRN,
  observations: [],
  observation_count: 0,
  inventory_scope: {
    cluster: 'prod-eu',
    namespaces: ['apps'],
    ttl_secs: 86400,
  },
  inventory_configured: true,
  coverage: 'complete',
  coverage_missing: [],
  limitations: [],
};

const usageView = {
  account: 'acct-alpha',
  repository: 'libs',
  digest: DIGEST,
  windows: [],
  window_count: 0,
  totals: {
    authorized: 0,
    bytes_emitted: 0,
    cache_hits: 0,
    cache_misses: 0,
    cache_unknown: 0,
    cancelled: 0,
    completed: 0,
    failed: 0,
    heads: 0,
    last_access: 0,
    ranges: 0,
    started: 0,
    window_start: 0,
  },
  window_seconds: 3600,
  retention_seconds: 86400,
  coverage: 'partial: one process',
  completion: 'whole body emitted by the server',
  limitations: [],
};

const detailOf = (hit: typeof rawHit) => ({
  ...hit,
  blob: {
    digest: hit.digest,
    scope: 'global',
    size_bytes: hit.size_bytes,
    updated_at: hit.updated_at,
  },
  published: { ...hit, published_at: hit.updated_at },
  trust: { state: 'trusted', decision: null },
  lineage: { subject: null, referrers: [] },
});

/** Fulfills every API read of the three screens with the fixed payloads. */
const stubApi = async (page: Page) => {
  await page.route('**/api/v1/**', async route => {
    const path = new URL(route.request().url()).pathname;
    const json = (body: unknown) =>
      route.fulfill({
        contentType: 'application/json',
        body: JSON.stringify(body),
      });
    if (path.endsWith('/capabilities')) {
      return json({
        formats: [
          { name: 'raw', modes: ['hosted', 'proxy', 'group'] },
          { name: 'pypi', modes: ['hosted', 'proxy', 'group'] },
        ],
      });
    }
    if (path.endsWith('/search')) {
      return json({
        total: 2,
        more: false,
        limit: 20,
        offset: 0,
        results: [rawHit, normalHit],
      });
    }
    if (path.includes('/packages/')) {
      return json(detailOf(rawHit));
    }
    if (path.endsWith('/audit/events')) {
      return json({
        events: [auditEvent],
        next_cursor: null,
        coverage: 'the durable outbox history of this account',
        retention: 'no retention: entries are not purged',
      });
    }
    if (path.endsWith('/observability/sources')) {
      return json({ sources: [] });
    }
    if (path.endsWith('/risk/assessments')) {
      return json(riskView);
    }
    if (path.endsWith('/runtime/observations')) {
      return json(runtimeView);
    }
    if (path.endsWith('/observability/artifact-usage')) {
      return json(usageView);
    }
    return json({});
  });
};

/** The document itself must not be wider than the viewport. */
const expectNoHorizontalOverflow = async (page: Page, width: number) => {
  const measured = await page.evaluate(() => ({
    innerWidth: window.innerWidth,
    documentWidth: document.documentElement.scrollWidth,
    bodyWidth: document.body.scrollWidth,
  }));
  expect(measured.innerWidth).toBe(width);
  expect(measured.documentWidth).toBeLessThanOrEqual(width);
  expect(measured.bodyWidth).toBeLessThanOrEqual(width);
};

/**
 * Logout and the navigation tabs reachable at this width: in the
 * desktop row from the large breakpoint up, through the compact
 * menu below it. Each is focused, as keyboard reachability asks.
 */
const expectHeaderReachable = async (page: Page, width: number) => {
  if (width >= 1024) {
    const logout = page.getByTestId('header-logout');
    await expect(logout).toBeVisible();
    const box = await logout.boundingBox();
    if (!box) throw new Error('Logout has no box at this width');
    expect(box.x + box.width).toBeLessThanOrEqual(width);
    await logout.focus();
    await expect(logout).toBeFocused();
    const tabs = page.getByTestId('header-nav-desktop').getByRole('link');
    expect(await tabs.count()).toBeGreaterThan(0);
    await expect(tabs.first()).toBeVisible();
    await tabs.first().focus();
    await expect(tabs.first()).toBeFocused();
  } else {
    const toggle = page.getByTestId('header-mobile-menu-toggle');
    await expect(toggle).toBeVisible();
    const toggleBox = await toggle.boundingBox();
    if (!toggleBox) throw new Error('Menu toggle has no box at this width');
    expect(toggleBox.x + toggleBox.width).toBeLessThanOrEqual(width);
    await toggle.click();
    const logout = page.getByTestId('header-logout-mobile');
    await expect(logout).toBeVisible();
    const box = await logout.boundingBox();
    if (!box) throw new Error('Logout has no box at this width');
    expect(box.x + box.width).toBeLessThanOrEqual(width);
    await logout.focus();
    await expect(logout).toBeFocused();
    const mobileTabs = page.getByTestId('header-nav-mobile').getByRole('link');
    expect(await mobileTabs.count()).toBeGreaterThan(0);
    // The open drawer is modal: it closes with Escape, as a person
    // reaching for the keyboard would close it.
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('header-nav-mobile')).toBeHidden();
  }
};

test('browse, scoped activity and detail do not displace the document at narrow widths', async ({
  page,
}) => {
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await page.addInitScript(() => {
    sessionStorage.setItem(
      'hodei-auth-session',
      JSON.stringify({
        user: {
          id: 'user-1',
          name: 'A Very Long Display Name For The Header',
        },
        token: 'layout-probe-token',
      })
    );
  });
  await stubApi(page);

  let detailHref: string | null = null;
  for (const width of [320, 375, 768, 1280]) {
    await page.setViewportSize({ width, height: 900 });

    await page.goto('/console/browse');
    const longLink = page.getByRole('link', { name: LONG_NAME });
    await expect(longLink).toBeVisible();
    // The Raw digest stands once, labelled, truncated with the full
    // value behind its title; the other version stays visible.
    await expect(page.getByText(DIGEST, { exact: true })).toBeVisible();
    await expect(page.getByText('2.32.3', { exact: true })).toBeVisible();
    await expectNoHorizontalOverflow(page, width);
    await expectHeaderReachable(page, width);
    detailHref = await longLink.getAttribute('href');

    if (width === 375) {
      await page.getByRole('button', { name: `Copy digest ${DIGEST}` }).click();
      const copied = await page.evaluate(() => navigator.clipboard.readText());
      expect(copied).toBe(DIGEST);
    }

    const activity = `/console/activity?artifact_hrn=${encodeURIComponent(ARTIFACT_HRN)}&repository=libs&digest=${encodeURIComponent(DIGEST)}`;
    await page.goto(activity);
    await expect(
      page.getByText(ARTIFACT_HRN, { exact: true }).first()
    ).toBeVisible();
    await expectNoHorizontalOverflow(page, width);
    await expectHeaderReachable(page, width);

    expect(detailHref).toBeTruthy();
    await page.goto(detailHref as string);
    await expect(page.getByText(DIGEST, { exact: true }).first()).toBeVisible();
    await expectNoHorizontalOverflow(page, width);
    await expectHeaderReachable(page, width);
  }
});
