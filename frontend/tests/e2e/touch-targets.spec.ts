/**
 * Touch targets of the dashboard links, measured in a real browser.
 *
 * WCAG 2.5.8 asks for at least 24 CSS px in each dimension. jsdom
 * cannot measure layout, so the pixel guarantee is pinned here: the
 * dashboard links and the way back from a scoped activity line are
 * measured at a phone width and at a desktop width, with the focus
 * ring checked after reaching them by keyboard, as a person would.
 */

import { expect, test, type Locator, type Page } from '@playwright/test';

const DIGEST = `sha256:${'b'.repeat(64)}`;
const ARTIFACT_HRN = `hrn:hodei:artifacts:eu:acme:artifact/libs/sha256-${'b'.repeat(64)}`;

const usageView = {
  account: 'acct-alpha',
  stored_bytes: 2048,
  in_flight_bytes: 0,
  active_uploads: 1,
  limits: {
    max_stored_bytes_per_account: null,
    max_concurrent_uploads_per_account: null,
    retry_after_secs: 30,
  },
  accounting: {
    durable_storage: {
      authority: 'in-process',
      durable: false,
      stored_bytes: 2048,
      limit: null,
    },
    in_flight: {
      authority: 'in-process',
      durable: false,
      bytes: 0,
    },
    session_counters: {
      authority: 'in-process',
      durable: false,
      active_uploads: 1,
      note: 'this deployment has no durable quota authority',
    },
  },
  note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
};

/** Fulfills every API read of the two screens with fixed payloads. */
const stubApi = async (page: Page) => {
  await page.route('**/api/v1/**', async route => {
    const path = new URL(route.request().url()).pathname;
    const json = (body: unknown) =>
      route.fulfill({
        contentType: 'application/json',
        body: JSON.stringify(body),
      });
    if (path.endsWith('/account/usage')) {
      return json(usageView);
    }
    if (path.endsWith('/audit/events')) {
      return json({
        events: [],
        next_cursor: null,
        coverage: 'the durable outbox history of this account',
        retention: 'no retention: entries are not purged',
      });
    }
    if (path.endsWith('/observability/sources')) {
      return json({ sources: [] });
    }
    if (path.endsWith('/risk/assessments')) {
      return json({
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
        reasons: [
          { dimension: 'dependency', detail: 'Two criticals reach it' },
        ],
      });
    }
    if (path.endsWith('/runtime/observations')) {
      return json({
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
      });
    }
    if (path.endsWith('/observability/artifact-usage')) {
      return json({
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
      });
    }
    return json({});
  });
};

const signIn = async (page: Page) => {
  await page.addInitScript(() => {
    sessionStorage.setItem(
      'hodei-auth-session',
      JSON.stringify({
        user: { id: 'user-1', name: 'Touch Probe' },
        token: 'touch-probe-token',
      })
    );
  });
};

/** The box a finger or a pointer actually lands on: at least 24x24. */
const expectTouchTarget = async (link: Locator, label: string) => {
  const box = await link.boundingBox();
  if (!box) throw new Error(`${label} has no box`);
  expect(box.width, `${label} width`).toBeGreaterThanOrEqual(24);
  expect(box.height, `${label} height`).toBeGreaterThanOrEqual(24);
  return box;
};

/** Tabs until the link holds the focus, as keyboard travel reaches it. */
const tabTo = async (page: Page, link: Locator) => {
  await page.evaluate(() => {
    (document.activeElement as HTMLElement | null)?.blur();
    document.body.focus();
  });
  for (let attempt = 0; attempt < 60; attempt++) {
    await page.keyboard.press('Tab');
    if (await link.evaluate(el => el === document.activeElement)) {
      return;
    }
  }
  throw new Error('keyboard travel never reached the link');
};

/** A focused link shows the console ring, not the bare default outline. */
const expectVisibleFocus = async (link: Locator, label: string) => {
  await expect(link).toBeFocused();
  const shadow = await link.evaluate(el => getComputedStyle(el).boxShadow);
  expect(shadow, `${label} focus ring`).not.toBe('none');
};

const overlaps = (
  a: { x: number; y: number; width: number; height: number },
  b: { x: number; y: number; width: number; height: number }
) =>
  a.x < b.x + b.width &&
  b.x < a.x + a.width &&
  a.y < b.y + b.height &&
  b.y < a.y + a.height;

test('dashboard links keep a 24px touch target at phone and desktop widths', async ({
  page,
}) => {
  await signIn(page);
  await stubApi(page);

  const dashboardLinks: Array<[string, string, string]> = [
    [
      'dashboard-access-policies-link',
      'IAM access policies',
      '/settings/policies',
    ],
    ['dashboard-usage-details-link', 'View details', '/console/usage'],
    ['dashboard-repositories-link', 'Repositories', '/console/repositories'],
    ['dashboard-browse-link', 'Browse artifacts', '/console/browse'],
    ['dashboard-activity-link', 'Account activity', '/console/activity'],
  ];

  for (const width of [375, 1366]) {
    await page.setViewportSize({ width, height: 900 });
    await page.goto('/');

    const boxes: Array<{
      label: string;
      box: Awaited<ReturnType<typeof expectTouchTarget>>;
    }> = [];
    for (const [testId, label, href] of dashboardLinks) {
      const link = page.getByTestId(testId);
      await expect(link).toBeVisible();
      await expect(link).toHaveText(label);
      expect(await link.getAttribute('href')).toBe(href);
      boxes.push({ label, box: await expectTouchTarget(link, label) });
    }

    // No two targets land on top of each other at either width.
    for (let i = 0; i < boxes.length; i++) {
      for (let j = i + 1; j < boxes.length; j++) {
        expect(
          overlaps(boxes[i].box, boxes[j].box),
          `${boxes[i].label} overlaps ${boxes[j].label} at ${width}px`
        ).toBe(false);
      }
    }

    for (const [testId, label] of [
      dashboardLinks[0],
      dashboardLinks[1],
    ] as Array<[string, string, string]>) {
      const link = page.getByTestId(testId);
      await tabTo(page, link);
      await expectVisibleFocus(link, label);
    }
  }
});

test('the way back from a scoped activity line keeps a 24px touch target', async ({
  page,
}) => {
  await signIn(page);
  await stubApi(page);

  const activity = `/console/activity?artifact_hrn=${encodeURIComponent(ARTIFACT_HRN)}&repository=libs&digest=${encodeURIComponent(DIGEST)}`;

  for (const width of [375, 1366]) {
    await page.setViewportSize({ width, height: 900 });
    await page.goto(activity);

    const link = page.getByRole('link', {
      name: 'View the whole account activity',
    });
    await expect(link).toBeVisible();
    expect(await link.getAttribute('href')).toBe('/console/activity');
    const box = await expectTouchTarget(
      link,
      'View the whole account activity'
    );
    expect(box.x + box.width).toBeLessThanOrEqual(width);

    const heading = page.getByRole('heading', {
      name: /Timeline — what happened/,
    });
    const headingBox = await heading.boundingBox();
    if (!headingBox) throw new Error('Timeline heading has no box');
    expect(overlaps(box, headingBox)).toBe(false);

    await tabTo(page, link);
    await expectVisibleFocus(link, 'View the whole account activity');
  }
});
