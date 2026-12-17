/**
 * The activity line against the real wire.
 *
 * Verifies the HSP-524 acceptance with the server's own shapes:
 * one mixed chronological line (not one table per resource), cursor
 * pagination, client-side filters over the loaded entries, the
 * delivery sources as a facet of the same screen, the artifact
 * scope joining risk/runtime/usage at their own times, and the
 * three honest states — empty, denied (in one sentence, with
 * nothing of the read in the DOM) and error — kept distinct.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, describe, expect, expectTypeOf, it } from 'vitest';

import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import type { paths } from '@/shared/types/api-contract.generated';

import type { auditEvents } from '../../api/consoleApi';
import type {
  ArtifactUsage,
  AuditEvent,
  AuditEventsPage,
  AuditSources,
  RiskAssessment,
  RuntimeObservations,
} from '../../api/types';
import { ActivityTimelineView } from '../../components/ActivityTimelineView';
import type { ActivityScope } from '../../components/ActivityTimelineView';

type CanonicalAuditPage =
  paths['/api/v1/audit/events']['get']['responses'][200]['content']['application/json'];

const DIGEST = `sha256:${'a'.repeat(64)}`;
const OTHER_DIGEST = `sha256:${'c'.repeat(64)}`;
const ARTIFACT_HRN = `hrn:hodei:artifacts:eu:acme:artifact/libs/sha256-${'a'.repeat(64)}`;

const auditEvent = (overrides: Partial<AuditEvent>): AuditEvent => ({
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
  ...overrides,
});

const pageOf = (
  events: AuditEvent[],
  nextCursor: string | null
): CanonicalAuditPage => ({
  events,
  next_cursor: nextCursor,
  coverage: 'the durable outbox history of this account',
  retention: 'no retention: entries are not purged',
});

const sourcesView: AuditSources = {
  sources: [
    {
      name: 'outbox',
      scope: 'the whole deployment queue, counts only',
      heartbeat_at: null,
      checkpoint: null,
      lag_secs: 12,
      waiting: 3,
      max_attempts: 2,
      status: 'observed',
    },
  ],
};

const riskView: RiskAssessment = {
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

const runtimeView: RuntimeObservations = {
  account: 'acct-alpha',
  artifact_hrn: ARTIFACT_HRN,
  observations: [
    {
      cluster: 'prod-eu',
      container: 'app',
      deployment_hrn: 'hrn:prod:deploy:eu:acme:deployment/web',
      deployment_name: 'web',
      deployment_revision: '3',
      desired_image: 'registry.example/libs/app:latest',
      digest_provenance: 'pinned-in-spec',
      effective_digest: DIGEST,
      effective_image_id: `containerd://image${'b'.repeat(64)}`,
      evidence_id: 'ev-1',
      expired: false,
      expires_at: '2026-12-20T00:00:00Z',
      first_seen_at: '2026-11-30T08:00:00Z',
      generation: 3,
      last_seen_at: '2026-12-08T08:00:00Z',
      namespace: 'apps',
      owner: {
        app_name: null,
        instance: null,
        managed_by: null,
        helm_release: null,
        helm_namespace: null,
      },
      pod_names: ['web-abc'],
      producer: {
        kind: 'deployment-collector',
        id: 'collector-1',
        version: null,
      },
      state: 'observed',
      uid: 'uid-1',
      verification: { method: null, status: 'VERIFIED', verified_by: null },
    },
  ],
  observation_count: 1,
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

const WINDOW_START = Math.floor(Date.parse('2026-12-03T00:00:00Z') / 1000);

const usageView: ArtifactUsage = {
  account: 'acct-alpha',
  repository: 'libs',
  digest: DIGEST,
  windows: [
    {
      authorized: 4,
      bytes_emitted: 1024,
      cache_hits: 1,
      cache_misses: 2,
      cache_mixed: 0,
      cache_unknown: 0,
      cancelled: 0,
      completed: 3,
      failed: 0,
      heads: 1,
      last_access: WINDOW_START + 60,
      ranges: 0,
      started: 3,
      window_start: WINDOW_START,
    },
  ],
  window_count: 1,
  totals: {
    authorized: 4,
    bytes_emitted: 1024,
    cache_hits: 1,
    cache_misses: 2,
    cache_mixed: 0,
    cache_unknown: 0,
    cancelled: 0,
    completed: 3,
    failed: 0,
    heads: 1,
    last_access: WINDOW_START + 60,
    ranges: 0,
    started: 3,
  },
  window_seconds: 3600,
  retention_seconds: 86400,
  coverage: 'partial: one process',
  completion: 'whole body emitted by the server',
  limitations: ['volatile: a restart forgets it'],
};

const scope: ActivityScope = {
  artifactHrn: ARTIFACT_HRN,
  repository: 'libs',
  digest: DIGEST,
};

const renderView = (viewScope?: ActivityScope) =>
  render(
    <MemoryRouter>
      <ActivityTimelineView scope={viewScope} />
    </MemoryRouter>
  );

const entryKinds = (): string[] =>
  screen
    .getAllByTestId('activity-entry')
    .map(entry => entry.getAttribute('data-kind') ?? '');

describe('ActivityTimelineView', () => {
  it('uses the canonical page type of the audit producer', () => {
    expectTypeOf<
      Awaited<ReturnType<typeof auditEvents>>
    >().toEqualTypeOf<AuditEventsPage>();
    expectTypeOf<AuditEventsPage>().toEqualTypeOf<CanonicalAuditPage>();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
  });

  it('shows the account line newest-first with the sources facet beside it', async () => {
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(
          pageOf(
            [
              auditEvent({
                event_id: 'evt-new',
                action: 'artifact.download',
                actor: 'bob',
                occurred_at: '2026-12-10T10:00:00Z',
                delivery_state: 'pending',
                delivered_at: null,
                digest: null,
              }),
              auditEvent({}),
            ],
            null
          )
        )
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      )
    );

    renderView();

    const entries = await screen.findAllByTestId('activity-entry');
    expect(entries).toHaveLength(2);
    expect(entries[0]).toHaveTextContent('artifact.download');
    expect(entries[1]).toHaveTextContent('artifact.promote');
    expect(
      screen.getByText('the durable outbox history of this account')
    ).toBeInTheDocument();

    const source = await screen.findByTestId('audit-source');
    expect(source).toHaveTextContent('outbox');
    expect(source).toHaveTextContent('Waiting');
    expect(source).toHaveTextContent('3');
    expect(source).toHaveTextContent('12s');
    expect(source).toHaveTextContent('Not stamped yet: unknown');
  });

  it('joins risk, runtime and usage into the artifact-scoped line, interleaved by time', async () => {
    const seen = { riskHrn: '', usageParams: '' };
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(
          pageOf(
            [
              auditEvent({
                event_id: 'evt-other',
                action: 'artifact.other',
                occurred_at: '2026-12-12T10:00:00Z',
                digest: OTHER_DIGEST,
              }),
              auditEvent({}),
            ],
            null
          )
        )
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      ),
      http.get('/api/v1/risk/assessments', ({ request }) => {
        seen.riskHrn =
          new URL(request.url).searchParams.get('artifact_hrn') ?? '';
        return HttpResponse.json(riskView);
      }),
      http.get('/api/v1/runtime/observations', () =>
        HttpResponse.json(runtimeView)
      ),
      http.get('/api/v1/observability/artifact-usage', ({ request }) => {
        const url = new URL(request.url);
        seen.usageParams = `${url.searchParams.get('repository')}|${url.searchParams.get('digest')}`;
        return HttpResponse.json(usageView);
      })
    );

    renderView(scope);

    // runtime (12-08), risk (12-05), usage (12-03), audit (12-01);
    // the other-digest audit event (12-12) is narrowed out by scope.
    await waitFor(() => {
      expect(screen.getAllByTestId('activity-entry')).toHaveLength(4);
    });
    expect(screen.getByText(/Scoped to artifact/)).toBeInTheDocument();
    expect(entryKinds()).toEqual(['runtime', 'risk', 'usage', 'audit']);
    expect(screen.queryByText('artifact.other')).not.toBeInTheDocument();
    expect(screen.getByText('Risk assessment')).toBeInTheDocument();
    expect(screen.getByText('web · app')).toBeInTheDocument();
    expect(screen.getByText('Artifact usage window')).toBeInTheDocument();
    expect(seen.riskHrn).toBe(ARTIFACT_HRN);
    expect(seen.usageParams).toBe(`libs|${DIGEST}`);

    // WCAG 2.5.8: the way back to the whole account line keeps a 24px
    // minimum touch target height (min-h-6 = 1.5rem; jsdom cannot
    // measure pixels, so the class contract is what is pinned here).
    const wholeActivity = screen.getByRole('link', {
      name: 'View the whole account activity',
    });
    expect(wholeActivity).toHaveAttribute('href', '/console/activity');
    expect(wholeActivity.classList.contains('min-h-6')).toBe(true);
    expect(wholeActivity.classList.contains('inline-flex')).toBe(true);
  });

  it('filters by kind, text and delivery state over the loaded entries', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(
          pageOf(
            [
              auditEvent({
                event_id: 'evt-new',
                action: 'artifact.download',
                actor: 'bob',
                occurred_at: '2026-12-10T10:00:00Z',
                delivery_state: 'pending',
                delivered_at: null,
                digest: null,
              }),
              auditEvent({}),
            ],
            null
          )
        )
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      )
    );

    renderView();
    await screen.findAllByTestId('activity-entry');

    await user.click(screen.getByRole('button', { name: 'Audit' }));
    expect(screen.getAllByTestId('activity-entry')).toHaveLength(2);

    const search = screen.getByLabelText('Search action, resource or actor');
    await user.type(search, 'alice');
    const onlyAlice = screen.getAllByTestId('activity-entry');
    expect(onlyAlice).toHaveLength(1);
    expect(onlyAlice[0]).toHaveTextContent('artifact.promote');

    await user.clear(search);
    await user.selectOptions(
      screen.getByLabelText('Delivery state'),
      'pending'
    );
    const onlyPending = screen.getAllByTestId('activity-entry');
    expect(onlyPending).toHaveLength(1);
    expect(onlyPending[0]).toHaveTextContent('artifact.download');
  });

  it('walks the audit history by cursor with Load more', async () => {
    const user = userEvent.setup();
    const cursors: (string | null)[] = [];
    server.use(
      http.get('/api/v1/audit/events', ({ request }) => {
        const cursor = new URL(request.url).searchParams.get('cursor');
        cursors.push(cursor);
        if (cursor === null) {
          return HttpResponse.json(
            pageOf([auditEvent({ event_id: 'evt-page1' })], 'cursor-2')
          );
        }
        if (cursor === 'cursor-2') {
          return HttpResponse.json(
            pageOf(
              [
                auditEvent({
                  event_id: 'evt-page2',
                  action: 'artifact.publish',
                  occurred_at: '2026-11-20T10:00:00Z',
                }),
              ],
              null
            )
          );
        }
        return HttpResponse.text('bad cursor', { status: 400 });
      }),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      )
    );

    renderView();
    const firstPage = await screen.findAllByTestId('activity-entry');
    expect(firstPage).toHaveLength(1);
    expect(firstPage[0]).toHaveTextContent('artifact.promote');
    expect(document.body.textContent).not.toContain('artifact.publish');

    await user.click(
      screen.getByRole('button', { name: 'Load more activity' })
    );

    await waitFor(() => {
      expect(screen.getAllByTestId('activity-entry')).toHaveLength(2);
    });
    expect(document.body.textContent).toContain('artifact.publish');
    expect(cursors).toEqual([null, 'cursor-2']);
    expect(
      screen.queryByRole('button', { name: 'Load more activity' })
    ).not.toBeInTheDocument();
  });

  it('distinguishes empty from denied and from error', async () => {
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(pageOf([], null))
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json({ sources: [] })
      )
    );

    const { unmount } = renderView();
    expect(
      await screen.findByText(
        'No activity has been recorded for this account yet.'
      )
    ).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(
      screen.getByText(
        'No audit delivery sources are declared by this deployment.'
      )
    ).toBeInTheDocument();
    unmount();

    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json({ error: 'unavailable' }, { status: 503 })
      )
    );
    renderView();
    expect(
      await screen.findByText(/The service cannot answer right now/)
    ).toBeInTheDocument();
    expect(
      screen.queryByText('No activity has been recorded for this account yet.')
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId('activity-entry')).not.toBeInTheDocument();
  });

  it('denied shows the motive in one sentence and renders no content of the read', async () => {
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(
          { error: 'permission', message: 'SECRET-EVENT-MARKER' },
          { status: 403 }
        )
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(
          { error: 'permission', message: 'SECRET-SOURCE-MARKER' },
          { status: 403 }
        )
      )
    );

    renderView();

    expect(
      await screen.findByText(
        'Reading your account audit history requires the Investigate permission on its audit-history resource.'
      )
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        'Reading the audit delivery sources requires the AccessAdminApi permission on the administrative surface.'
      )
    ).toBeInTheDocument();
    const alerts = screen.getAllByRole('alert');
    expect(alerts).toHaveLength(2);
    for (const alert of alerts) {
      expect(alert).toHaveTextContent('You are not allowed to do this');
    }
    expect(document.body.textContent).not.toContain('SECRET-EVENT-MARKER');
    expect(document.body.textContent).not.toContain('SECRET-SOURCE-MARKER');
    expect(screen.queryByTestId('activity-entry')).not.toBeInTheDocument();
    expect(screen.queryByTestId('audit-source')).not.toBeInTheDocument();
    expect(
      screen.queryByText('No activity has been recorded for this account yet.')
    ).not.toBeInTheDocument();
  });

  it('a denied scoped read names its own permission while permitted kinds still join', async () => {
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(pageOf([auditEvent({})], null))
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      ),
      http.get('/api/v1/risk/assessments', () =>
        HttpResponse.json(
          { error: 'permission', message: 'SECRET-RISK-MARKER' },
          { status: 403 }
        )
      ),
      http.get('/api/v1/runtime/observations', () =>
        HttpResponse.json(runtimeView)
      ),
      http.get('/api/v1/observability/artifact-usage', () =>
        HttpResponse.json(usageView)
      )
    );

    renderView(scope);

    expect(
      await screen.findByText(
        'Reading the risk assessment of this artifact requires the Investigate permission on it.'
      )
    ).toBeInTheDocument();
    expect(document.body.textContent).not.toContain('SECRET-RISK-MARKER');
    expect(screen.queryByText('Risk assessment')).not.toBeInTheDocument();
    // The permitted reads still compose the line without the risk entry.
    expect(await screen.findByText('web · app')).toBeInTheDocument();
    expect(entryKinds()).toEqual(['runtime', 'usage', 'audit']);
    expect(
      within(document.body).queryByText('Two criticals reach it')
    ).not.toBeInTheDocument();
  });

  it('a same-session denial on refetch hides cached audit and source content', async () => {
    let denied = false;
    server.use(
      http.get('/api/v1/audit/events', () =>
        denied
          ? HttpResponse.json(
              { error: 'permission', message: 'SECRET-EVENT-MARKER' },
              { status: 403 }
            )
          : HttpResponse.json(pageOf([auditEvent({})], null))
      ),
      http.get('/api/v1/observability/sources', () =>
        denied
          ? HttpResponse.json(
              { error: 'permission', message: 'SECRET-SOURCE-MARKER' },
              { status: 403 }
            )
          : HttpResponse.json(sourcesView)
      )
    );

    const { queryClient } = renderView();
    const entriesBefore = await screen.findAllByTestId('activity-entry');
    expect(entriesBefore).toHaveLength(1);
    expect(entriesBefore[0]).toHaveTextContent('artifact.promote');
    expect(
      screen.getByText('the durable outbox history of this account')
    ).toBeInTheDocument();
    expect(await screen.findByTestId('audit-source')).toBeInTheDocument();

    denied = true;
    void queryClient.refetchQueries();

    expect(
      await screen.findByText(
        'Reading your account audit history requires the Investigate permission on its audit-history resource.'
      )
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        'Reading the audit delivery sources requires the AccessAdminApi permission on the administrative surface.'
      )
    ).toBeInTheDocument();
    expect(screen.queryByTestId('activity-entry')).not.toBeInTheDocument();
    expect(screen.queryByTestId('audit-source')).not.toBeInTheDocument();
    expect(
      screen.queryByText('the durable outbox history of this account')
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText('no retention: entries are not purged')
    ).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain('artifact.promote');
    expect(document.body.textContent).not.toContain('SECRET-EVENT-MARKER');
    expect(document.body.textContent).not.toContain('SECRET-SOURCE-MARKER');
  });

  it('a same-session denial on refetch hides cached runtime and usage coverage while permitted kinds compose', async () => {
    let scopedDenied = false;
    server.use(
      http.get('/api/v1/audit/events', () =>
        HttpResponse.json(pageOf([auditEvent({})], null))
      ),
      http.get('/api/v1/observability/sources', () =>
        HttpResponse.json(sourcesView)
      ),
      http.get('/api/v1/risk/assessments', () => HttpResponse.json(riskView)),
      http.get('/api/v1/runtime/observations', () =>
        scopedDenied
          ? HttpResponse.json(
              { error: 'permission', message: 'SECRET-RUNTIME-MARKER' },
              { status: 403 }
            )
          : HttpResponse.json(runtimeView)
      ),
      http.get('/api/v1/observability/artifact-usage', () =>
        scopedDenied
          ? HttpResponse.json(
              { error: 'permission', message: 'SECRET-USAGE-MARKER' },
              { status: 403 }
            )
          : HttpResponse.json(usageView)
      )
    );

    const { queryClient } = renderView(scope);
    await waitFor(() => {
      expect(screen.getAllByTestId('activity-entry')).toHaveLength(4);
    });
    expect(screen.getByText(/Runtime coverage:/)).toBeInTheDocument();
    expect(screen.getByText(/Usage coverage:/)).toBeInTheDocument();

    scopedDenied = true;
    void queryClient.refetchQueries();

    expect(
      await screen.findByText(
        'Reading the runtime observations of this artifact requires the Investigate permission on it.'
      )
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        'Reading the usage of this artifact requires the ReadRepository permission on its repository.'
      )
    ).toBeInTheDocument();
    expect(screen.queryByText(/Runtime coverage:/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Usage coverage:/)).not.toBeInTheDocument();
    expect(screen.queryByText('web · app')).not.toBeInTheDocument();
    expect(screen.queryByText('Artifact usage window')).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain('SECRET-RUNTIME-MARKER');
    expect(document.body.textContent).not.toContain('SECRET-USAGE-MARKER');
    // The permitted reads keep composing the line without the denied ones.
    expect(entryKinds()).toEqual(['risk', 'audit']);
  });

  it.each([320, 375, 768, 1280])(
    'keeps a long artifact HRN breakable inside the scoped banner at %spx width',
    async width => {
      Object.defineProperty(window, 'innerWidth', {
        configurable: true,
        value: width,
      });
      window.dispatchEvent(new Event('resize'));
      server.use(
        http.get('/api/v1/audit/events', () =>
          HttpResponse.json(pageOf([auditEvent({})], null))
        ),
        http.get('/api/v1/observability/sources', () =>
          HttpResponse.json(sourcesView)
        ),
        http.get('/api/v1/risk/assessments', () => HttpResponse.json(riskView)),
        http.get('/api/v1/runtime/observations', () =>
          HttpResponse.json(runtimeView)
        ),
        http.get('/api/v1/observability/artifact-usage', () =>
          HttpResponse.json(usageView)
        )
      );

      renderView(scope);
      await screen.findAllByTestId('activity-entry');

      const hrnShown = screen.getAllByText(ARTIFACT_HRN);
      expect(
        hrnShown.some(element => element.getAttribute('title') === ARTIFACT_HRN)
      ).toBe(true);
      for (const element of hrnShown) {
        expect(element.className).toContain('break-all');
      }
      for (const element of screen.getAllByText(DIGEST)) {
        expect(element.className).toContain('break-all');
      }
      // Entry facts carry HRNs and digests too: they break anywhere
      // instead of widening the card.
      const resourceFact = screen.getByText(
        'hrn:hodei:artifacts:eu:acme:repository/libs'
      );
      expect(resourceFact.className).toContain('break-all');
      expect(resourceFact.className).toContain('min-w-0');
    }
  );
});
