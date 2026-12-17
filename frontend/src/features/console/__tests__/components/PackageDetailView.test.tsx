/**
 * The detail of an asset.
 *
 * What is measured here is what the console says about the asset and
 * what it does with the actions that change what the repository serves.
 * The promotion and the revocation ask first: they change what everybody
 * who reads that repository gets, and the person who did it cannot undo
 * it from a distance.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import { downloadAsset } from '../../api/consoleApi';
import { PackageDetailView } from '../../components/PackageDetailView';
import {
  QUARANTINED_EXPLANATION,
  TRUST_EXPLANATIONS,
} from '../../components/trustLabels';
import { InvestigationPanel } from '../../components/InvestigationPanel';

/** The digest of the asset. */
const theDigest = 'a'.repeat(64);
const subjectDigest = 'c'.repeat(64);
const referrerDigest = 'd'.repeat(64);

/** The asset, as the API answers it. */
const thePackage = {
  repository: 'libs',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: theDigest },
  size_bytes: 2048,
  updated_at: '2026-11-17T00:00:00Z',
  download: {
    kind: 'direct',
    surface: 'repository',
    repository: 'libs',
    path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  },
  promote: { kind: 'available' },
  blob: {
    digest: { algorithm: 'sha256', value: theDigest },
    scope: 'global',
    size_bytes: 2048,
    updated_at: '2026-11-17T00:00:00Z',
  },
  published: {
    package_name: 'requests',
    package_version: '2.32.3',
    digest: { algorithm: 'sha256', value: theDigest },
    size_bytes: 2048,
    published_at: '2026-11-17T00:00:00Z',
  },
  lineage: { subject: null, referrers: [] },
  capsule: {
    subject: 'hrn:hodei:artifacts:eu:acme:repository/libs',
    version: '1',
    content_hash: 'b'.repeat(64),
    profile: {
      subject: {
        partition: 'hodei',
        service: 'artifacts',
        region: 'eu',
        account_id: 'acme',
        resource_type: 'repository',
        resource_id: 'libs',
      },
      dimensions: [
        { name: 'integrity', state: 'verified', evidence: [] },
        { name: 'signature_state', state: 'missing', evidence: [] },
      ],
    },
  },
  trust: { state: 'quarantined', decision: null },
};

describe('PackageDetailView', () => {
  beforeEach(() => {
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json(thePackage)
      )
    );
  });

  afterEach(() => {
    useAuthStore.getState().setToken(null);
    document.title = 'Hodei Artifacts';
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('uses the server-selected npm surface with the session credential', async () => {
    const user = userEvent.setup();
    let authorization: string | null = null;
    let requested = false;
    useAuthStore.getState().setToken('npm-token');
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          download: {
            kind: 'direct',
            surface: 'npm',
            repository: 'apps',
            path: 'widget/-/widget-1.0.0.tgz',
          },
        })
      ),
      http.get('/npm/apps/widget/-/widget-1.0.0.tgz', ({ request }) => {
        requested = true;
        authorization = request.headers.get('authorization');
        return new HttpResponse('bytes');
      })
    );
    vi.stubGlobal(
      'URL',
      Object.assign(URL, {
        createObjectURL: () => 'blob:test',
        revokeObjectURL: () => {},
      })
    );
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="x" />
      </MemoryRouter>
    );
    await user.click(await screen.findByRole('button', { name: 'Download' }));
    await waitFor(() => expect(requested).toBe(true));
    expect(authorization).toBe('Bearer npm-token');
    vi.unstubAllGlobals();
  });

  it.each([
    {
      surface: 'npm' as const,
      repository: 'apps',
      path: 'widget/-/widget-1.0.0+build.tgz',
      expected: '/npm/apps/widget/-/widget-1.0.0+build.tgz',
    },
    {
      surface: 'npm' as const,
      repository: 'apps',
      path: '@acme/widget/-/widget-1.0.0+build.tgz',
      expected: '/npm/apps/%40acme/widget/-/widget-1.0.0+build.tgz',
    },
    {
      surface: 'repository' as const,
      repository: 'libs',
      path: 'raw/file+name.bin',
      expected: '/repository/libs/raw/file%2Bname.bin',
    },
    {
      surface: 'repository' as const,
      repository: 'libs',
      path: 'com/acme/widget/1.0.0+build/widget-1.0.0+build.jar',
      expected:
        '/repository/libs/com/acme/widget/1.0.0%2Bbuild/widget-1.0.0%2Bbuild.jar',
    },
  ])(
    'preserves protocol-specific download encoding for $path',
    async ({ surface, repository, path, expected }) => {
      let requestedPath = '';
      let authorization: string | null = null;
      useAuthStore.getState().setToken('encoding-token');
      server.use(
        http.get('*', ({ request }) => {
          requestedPath = new URL(request.url).pathname;
          authorization = request.headers.get('authorization');
          return new HttpResponse('bytes');
        })
      );
      await downloadAsset({ kind: 'direct', surface, repository, path });
      expect(requestedPath).toBe(expected);
      expect(authorization).toBe('Bearer encoding-token');
    }
  );

  it('does not offer a download when the service reports it unavailable', async () => {
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          download: { kind: 'unavailable', reason: 'Use the native client.' },
        })
      )
    );
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="x" />
      </MemoryRouter>
    );
    expect(
      await screen.findByText('Use the native client.')
    ).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: 'Download' })
    ).not.toBeInTheDocument();
  });

  it('shows Promote disabled with its reason when the preview previews no promotion permission', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          promote: {
            kind: 'unavailable',
            reason:
              'Your principal may not promote assets in this repository.',
          },
        })
      )
    );
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="x" />
      </MemoryRouter>
    );

    const promote = await screen.findByRole('button', { name: 'Promote' });
    expect(promote).toBeDisabled();
    expect(
      screen.getByText(
        'Your principal may not promote assets in this repository.'
      )
    ).toBeInTheDocument();

    await user.click(promote);
    expect(
      screen.queryByText('Promote to the trusted channel')
    ).not.toBeInTheDocument();
  });

  it('offers the ordinary Promote flow when the preview permits', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    const promote = await screen.findByRole('button', { name: 'Promote' });
    expect(promote).not.toBeDisabled();
    expect(
      screen.queryByTestId('package-detail-promote-reason')
    ).not.toBeInTheDocument();

    await user.click(promote);
    expect(
      await screen.findByText('Promote to the trusted channel')
    ).toBeInTheDocument();
  });

  it('says what the asset is in the Overview tab by default', async () => {
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    expect(
      (await screen.findAllByText(`sha256:${theDigest}`)).length
    ).toBeGreaterThan(0);
    expect(screen.getAllByText('2.0 KiB').length).toBeGreaterThan(0);
    expect(screen.getAllByText('2.32.3').length).toBeGreaterThan(0);
    expect(
      screen.getByText('libs · requests/2.32.3/requests-2.32.3.tar.gz')
    ).toBeInTheDocument();

    expect(screen.getByRole('tab', { name: 'Overview' })).toHaveAttribute(
      'aria-selected',
      'true'
    );
    expect(screen.getByRole('tab', { name: 'Evidence' })).toHaveAttribute(
      'aria-selected',
      'false'
    );
    expect(screen.getByRole('tab', { name: 'Trust' })).toHaveAttribute(
      'aria-selected',
      'false'
    );
    expect(screen.getByRole('tab', { name: 'Relationships' })).toHaveAttribute(
      'aria-selected',
      'false'
    );
  });

  it.each([theDigest, `sha256:${theDigest}`])(
    'omits Version in Identity when it repeats the digest (%s)',
    async packageVersion => {
      server.use(
        http.get('/api/v1/packages/:repository/*', () =>
          HttpResponse.json({
            ...thePackage,
            package_version: packageVersion,
            published: {
              ...thePackage.published,
              package_version: packageVersion,
            },
          })
        )
      );
      render(
        <MemoryRouter>
          <PackageDetailView repository="libs" path="x" />
        </MemoryRouter>
      );

      expect(
        await screen.findAllByText(`sha256:${theDigest}`)
      ).not.toHaveLength(0);
      expect(screen.queryByText('Version')).not.toBeInTheDocument();
      expect(screen.getByText('Digest')).toBeInTheDocument();
    }
  );

  it('still shows Version when it is a distinct value', async () => {
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    expect(await screen.findByText('Version')).toBeInTheDocument();
    expect(screen.getByText('2.32.3')).toBeInTheDocument();
  });

  it('distinguishes distribution trust from individual evidence statuses', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    expect(await screen.findByText('Quarantined')).toBeInTheDocument();

    await user.click(screen.getByRole('tab', { name: 'Evidence' }));
    expect(screen.getByText('integrity')).toBeInTheDocument();
    expect(screen.getByText('verified')).toBeInTheDocument();
    expect(
      screen.getByText(/distinct from distribution trust/i)
    ).toBeInTheDocument();
    expect(
      screen.getByText(/this API exposes no package route for them/i)
    ).toBeInTheDocument();

    await user.click(screen.getByRole('tab', { name: 'Trust' }));
    expect(
      screen.getByText(
        /explicit grant decision, not from the absence of findings/i
      )
    ).toBeInTheDocument();
    expect(
      screen.getByText(/No active grant decision is exposed/i)
    ).toBeInTheDocument();
  });

  it('explains Quarantined next to the badge without opening the Trust tab', async () => {
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    expect(await screen.findByText('Quarantined')).toBeInTheDocument();
    expect(
      screen.getByText(
        'Not served on the trusted channel until an explicit promotion grants it.'
      )
    ).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: 'Trust' })).toHaveAttribute(
      'aria-selected',
      'false'
    );
  });

  it('never renders missing, unverified, or indeterminate evidence as green/satisfactory', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          capsule: {
            ...thePackage.capsule,
            profile: {
              ...thePackage.capsule.profile,
              dimensions: [
                {
                  name: 'integrity',
                  state: 'verified',
                  reason: 'Digest matches stored blob',
                  evidence: [{ kind: 'sha256', match: true }],
                },
                {
                  name: 'signature_state',
                  state: 'missing',
                  evidence: [],
                },
                {
                  name: 'provenance',
                  state: 'unverified',
                  reason: 'Issuer key not trusted',
                  evidence: [],
                },
                {
                  name: 'sbom',
                  state: 'indeterminate',
                  evidence: [],
                },
                {
                  name: 'vulnerability_scan',
                  state: 'failed',
                  reason: 'Critical CVE detected',
                  evidence: ['CVE-2026-0001'],
                },
                {
                  name: 'custom_check',
                  state: 'unknown_state',
                  evidence: [],
                },
              ],
            },
          },
        })
      )
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Evidence' }));

    const verifiedBadge = screen.getByText('verified');
    expect(verifiedBadge).toHaveClass('bg-green-100');

    for (const nonPassingState of [
      'missing',
      'unverified',
      'indeterminate',
      'failed',
      'unknown_state',
    ]) {
      const badge = screen.getByText(nonPassingState);
      expect(badge).not.toHaveClass('bg-green-100');
    }

    expect(screen.getByText('Digest matches stored blob')).toBeInTheDocument();
    expect(screen.getByText('Issuer key not trusted')).toBeInTheDocument();
    expect(screen.getByText('CVE-2026-0001')).toBeInTheDocument();
    expect(
      screen.getAllByText('Not provided by the API').length
    ).toBeGreaterThan(0);
    expect(
      screen.getAllByText('No evidence items exposed').length
    ).toBeGreaterThan(0);
  });

  it('preserves identity and digest in Relationships and only links resolvable routes', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          lineage: {
            subject: { algorithm: 'sha256', value: subjectDigest },
            referrers: [
              {
                asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz.sig',
                digest: { algorithm: 'sha256', value: referrerDigest },
                size_bytes: 512,
                subject: { algorithm: 'sha256', value: theDigest },
              },
              {
                asset_path: '///',
                digest: { algorithm: 'sha256', value: 'e'.repeat(64) },
                size_bytes: 256,
                subject: { algorithm: 'sha256', value: theDigest },
              },
            ],
          },
        })
      )
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Relationships' }));

    // Subject digest is preserved, but NOT rendered as a link because asset_path is absent.
    expect(screen.getByText(`sha256:${subjectDigest}`)).toBeInTheDocument();
    expect(
      screen.getByText(/Asset path is not exposed for the subject digest/i)
    ).toBeInTheDocument();

    // Resolvable referrer renders a clickable link to the package route.
    const referrerLink = screen.getByRole('link', {
      name: 'requests/2.32.3/requests-2.32.3.tar.gz.sig',
    });
    expect(referrerLink).toHaveAttribute(
      'href',
      '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz.sig'
    );
    expect(screen.getByText(`sha256:${referrerDigest}`)).toBeInTheDocument();

    // Unresolvable referrer does NOT render a link, while preserving its digest.
    expect(screen.queryByRole('link', { name: '///' })).not.toBeInTheDocument();
    expect(screen.getByText(`sha256:${'e'.repeat(64)}`)).toBeInTheDocument();
    expect(
      screen.getByText(/Package route is not resolvable/i)
    ).toBeInTheDocument();
  });

  it('remains strictly read-only when inspecting all tabs', async () => {
    const user = userEvent.setup();
    const mutations: string[] = [];
    server.use(
      http.post('*', ({ request }) => {
        mutations.push(`POST ${request.url}`);
        return HttpResponse.json({});
      }),
      http.put('*', ({ request }) => {
        mutations.push(`PUT ${request.url}`);
        return HttpResponse.json({});
      }),
      http.patch('*', ({ request }) => {
        mutations.push(`PATCH ${request.url}`);
        return HttpResponse.json({});
      }),
      http.delete('*', ({ request }) => {
        mutations.push(`DELETE ${request.url}`);
        return HttpResponse.json({});
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await screen.findByRole('tab', { name: 'Overview' });
    await user.click(screen.getByRole('tab', { name: 'Evidence' }));
    await user.click(screen.getByRole('tab', { name: 'Trust' }));
    await user.click(screen.getByRole('tab', { name: 'Relationships' }));
    await user.click(screen.getByRole('tab', { name: 'Overview' }));
    await user.click(screen.getByRole('button', { name: /Promote/ }));
    const dialog = screen.getByRole('dialog');
    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    expect(mutations).toEqual([]);
  });

  it('does not revoke when the revocation dialog is cancelled', async () => {
    const user = userEvent.setup();
    const mutations: string[] = [];
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          trust: {
            state: 'trusted',
            decision: {
              decision_id: 'decision-1',
              actor: 'hrn:hodei:iam::acme:User/alice',
              granted_at: '2026-11-17T00:00:00Z',
            },
          },
        })
      ),
      http.post('*', ({ request }) => {
        mutations.push(`POST ${request.url}`);
        return HttpResponse.json({});
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));
    const dialog = screen.getByRole('dialog');
    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    expect(mutations).toEqual([]);
  });

  it('asks before it promotes with repository, path, and digest, and refreshes state on grant', async () => {
    const user = userEvent.setup();
    let promoted: unknown = null;
    let isTrusted = false;
    let detailFetches = 0;

    server.use(
      http.get('/api/v1/packages/:repository/*', () => {
        detailFetches += 1;
        return HttpResponse.json(
          isTrusted
            ? {
                ...thePackage,
                trust: {
                  state: 'trusted',
                  decision: {
                    decision_id: 'decision-1',
                    actor: 'hrn:hodei:iam::acme:User/alice',
                    granted_at: '2026-11-17T00:00:00Z',
                  },
                },
              }
            : thePackage
        );
      }),
      http.post('/api/v1/promotions', async ({ request }) => {
        promoted = await request.json();
        isTrusted = true;
        return HttpResponse.json({
          promoted: true,
          decision_id: 'decision-1',
          digest: `sha256:${theDigest}`,
          granted: [`sha256:${theDigest}`],
          risk_version: 42,
        });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Promote/ }));

    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText('Promote to the trusted channel')
    ).toBeInTheDocument();
    expect(within(dialog).getByText('libs')).toBeInTheDocument();
    expect(
      within(dialog).getByText('requests/2.32.3/requests-2.32.3.tar.gz')
    ).toBeInTheDocument();
    expect(within(dialog).getByText(`sha256:${theDigest}`)).toBeInTheDocument();
    expect(promoted).toBeNull();

    const fetchesBefore = detailFetches;
    await user.click(within(dialog).getByRole('button', { name: 'Promote' }));

    await waitFor(() =>
      expect(promoted).toEqual({
        repository: 'libs',
        path: 'requests/2.32.3/requests-2.32.3.tar.gz',
        digest: `sha256:${theDigest}`,
      })
    );

    expect(await screen.findByText('Trusted')).toBeInTheDocument();
    expect(screen.getByText('Promotion granted')).toBeInTheDocument();
    expect(screen.getAllByText('decision-1').length).toBeGreaterThan(0);
    expect(detailFetches).toBeGreaterThan(fetchesBefore);
  });

  it('requires both reason and grant reference before revoking, and refreshes state', async () => {
    const user = userEvent.setup();
    let revoked: unknown = null;
    let isTrusted = true;

    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json(
          isTrusted
            ? {
                ...thePackage,
                trust: {
                  state: 'trusted',
                  decision: {
                    decision_id: 'decision-1',
                    actor: 'hrn:hodei:iam::acme:User/alice',
                    granted_at: '2026-11-17T00:00:00Z',
                  },
                },
              }
            : thePackage
        )
      ),
      http.post('/api/v1/promotions/revoke', async ({ request }) => {
        revoked = await request.json();
        isTrusted = false;
        return HttpResponse.json({ revoked: 1 });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));

    expect(
      await screen.findByText('Revoke the concession')
    ).toBeInTheDocument();
    const confirm = screen.getByRole('button', { name: 'Revoke' });
    expect(confirm).toBeDisabled();
    expect(revoked).toBeNull();

    // Reason alone is not enough if grant decision ID is cleared.
    await user.type(
      screen.getByLabelText('Reason'),
      'the signature does not hold'
    );
    expect(confirm).toBeEnabled();

    const decisionInput = screen.getByLabelText('Grant decision ID');
    await user.clear(decisionInput);
    expect(confirm).toBeDisabled();

    await user.type(decisionInput, 'decision-1');
    expect(confirm).toBeEnabled();
    await user.click(confirm);

    await waitFor(() =>
      expect(revoked).toEqual({
        repository: 'libs',
        decision_id: 'decision-1',
        reason: 'the signature does not hold',
      })
    );

    expect(await screen.findByText('Quarantined')).toBeInTheDocument();
    expect(screen.getByText('Trust grant revoked')).toBeInTheDocument();
    // The refreshed state is narrated with the shared explanation, and
    // the affordance flips back to promoting.
    expect(
      screen.getByText(TRUST_EXPLANATIONS.quarantined)
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Promote/ })).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: /Revoke/ })
    ).not.toBeInTheDocument();
  });

  it('names the revocation consequence in the dialog before executing anything', async () => {
    const user = userEvent.setup();
    let revoked: unknown = null;
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          trust: {
            state: 'trusted',
            decision: {
              decision_id: 'decision-1',
              actor: 'hrn:hodei:iam::acme:User/alice',
              granted_at: '2026-11-17T00:00:00Z',
            },
          },
        })
      ),
      http.post('/api/v1/promotions/revoke', async ({ request }) => {
        revoked = await request.json();
        return HttpResponse.json({ revoked: 1 });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));
    const dialog = await screen.findByRole('dialog');
    // Before confirming, the dialog already says where the content goes
    // back to, in the same words the rest of the console uses.
    expect(dialog.textContent).toContain('returns to Quarantined');
    expect(dialog.textContent).toContain(TRUST_EXPLANATIONS.quarantined);
    expect(revoked).toBeNull();
  });

  it('shows a permission denial for revoking in one phrase and revokes nothing', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          trust: {
            state: 'trusted',
            decision: {
              decision_id: 'decision-1',
              actor: 'hrn:hodei:iam::acme:User/alice',
              granted_at: '2026-11-17T00:00:00Z',
            },
          },
        })
      ),
      http.post('/api/v1/promotions/revoke', () =>
        HttpResponse.json(
          { error: 'permission', message: 'forbidden' },
          { status: 403 }
        )
      )
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));
    await user.type(
      screen.getByLabelText('Reason'),
      'the signature does not hold'
    );
    const dialog = screen.getByRole('dialog');
    await user.click(within(dialog).getByRole('button', { name: 'Revoke' }));

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(screen.queryByText('Trust grant revoked')).not.toBeInTheDocument();
    expect(screen.getByText('Trusted')).toBeInTheDocument();
  });

  it('narrates the same quarantined state in the header, the Trust tab and the promote dialog', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    // Header, next to the badge.
    expect(
      await screen.findByText(QUARANTINED_EXPLANATION)
    ).toBeInTheDocument();

    // Trust tab, inside its panel.
    await user.click(screen.getByRole('tab', { name: 'Trust' }));
    expect(
      within(screen.getByRole('tabpanel')).getByText(
        TRUST_EXPLANATIONS.quarantined
      )
    ).toBeInTheDocument();

    // Promote dialog, before anything is granted.
    await user.click(screen.getByRole('button', { name: /Promote/ }));
    const dialog = await screen.findByRole('dialog');
    expect(dialog.textContent).toContain(TRUST_EXPLANATIONS.quarantined);
  });

  it('supports revoking by canonical digest when selected', async () => {
    const user = userEvent.setup();
    let revoked: unknown = null;

    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({
          ...thePackage,
          trust: {
            state: 'trusted',
            decision: {
              decision_id: 'decision-1',
              actor: 'hrn:hodei:iam::acme:User/alice',
              granted_at: '2026-11-17T00:00:00Z',
            },
          },
        })
      ),
      http.post('/api/v1/promotions/revoke', async ({ request }) => {
        revoked = await request.json();
        return HttpResponse.json({ revoked: 1 });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));

    await user.type(screen.getByLabelText('Reason'), 'compromised key');
    await user.click(screen.getByRole('radio', { name: 'By digest' }));
    await user.click(screen.getByRole('button', { name: 'Revoke' }));

    await waitFor(() =>
      expect(revoked).toEqual({
        repository: 'libs',
        digest: `sha256:${theDigest}`,
        reason: 'compromised key',
      })
    );

    // Also verify the granted decision details are visible in the Trust tab.
    await user.click(screen.getByRole('tab', { name: 'Trust' }));
    expect(screen.getByText('decision-1')).toBeInTheDocument();
    expect(
      screen.getByText('hrn:hodei:iam::acme:User/alice')
    ).toBeInTheDocument();
  });

  it('prevents duplicate promotion submissions while the mutation is in flight', async () => {
    const user = userEvent.setup();
    let postCount = 0;
    const deferred: { resolve?: () => void } = {};

    server.use(
      http.post('/api/v1/promotions', () => {
        postCount += 1;
        return new Promise(resolve => {
          deferred.resolve = () =>
            resolve(
              HttpResponse.json({
                promoted: true,
                decision_id: 'decision-1',
                digest: `sha256:${theDigest}`,
                granted: [`sha256:${theDigest}`],
                risk_version: 1,
              })
            );
        });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Promote/ }));
    const confirm = await screen.findByRole('button', { name: 'Promote' });
    await user.click(confirm);

    await waitFor(() => expect(confirm).toBeDisabled());
    await user.click(confirm);
    expect(postCount).toBe(1);

    deferred.resolve?.();
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
  });

  it('consolidates identity and size without duplicating equivalent facts', async () => {
    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    expect(await screen.findByText(`sha256:${theDigest}`)).toBeInTheDocument();
    expect(screen.getAllByText(`sha256:${theDigest}`)).toHaveLength(1);
    expect(screen.queryByText(theDigest)).not.toBeInTheDocument();
    expect(screen.getAllByText('2.0 KiB')).toHaveLength(1);
    expect(screen.getByText('libs')).toBeInTheDocument();
    expect(
      screen.getByText('requests/2.32.3/requests-2.32.3.tar.gz')
    ).toBeInTheDocument();
  });

  it('copies digest, reference, and clean shareable link without credentials', async () => {
    const user = userEvent.setup();
    const writeText = vi
      .spyOn(navigator.clipboard, 'writeText')
      .mockResolvedValue(undefined);
    useAuthStore.setState({ token: 'secret-bearer-token' });

    render(
      <MemoryRouter
        initialEntries={['/console/packages/libs/requests/2.32.3?token=leak']}
      >
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await screen.findByText(`sha256:${theDigest}`);

    await user.click(screen.getByRole('button', { name: 'Copy digest' }));
    expect(writeText).toHaveBeenLastCalledWith(`sha256:${theDigest}`);

    await user.click(screen.getByRole('button', { name: 'Copy reference' }));
    expect(writeText).toHaveBeenLastCalledWith(
      'libs/requests/2.32.3/requests-2.32.3.tar.gz'
    );

    await user.click(screen.getByRole('button', { name: 'Copy link' }));
    const copiedLink = writeText.mock.calls.at(-1)?.[0] ?? '';
    expect(copiedLink).toContain(
      `/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz?digest=sha256%3A${theDigest}`
    );
    expect(copiedLink).not.toContain('secret-bearer-token');
    expect(copiedLink).not.toContain('leak');

    useAuthStore.setState({ token: null });
  });

  it('warns when the expected digest in the URL does not match the current content', async () => {
    const expected = `sha256:${'f'.repeat(64)}`;
    render(
      <MemoryRouter
        initialEntries={[
          `/console/packages/libs/requests/2.32.3?digest=${encodeURIComponent(expected)}`,
        ]}
      >
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(
      'Content changed: this path no longer matches the expected digest'
    );
    expect(alert).toHaveTextContent(expected);
    expect(alert).toHaveTextContent(`sha256:${theDigest}`);
  });

  it('does not warn when the expected digest in the URL matches the current content', async () => {
    const expected = `sha256:${theDigest}`;
    render(
      <MemoryRouter
        initialEntries={[
          `/console/packages/libs/requests/2.32.3?digest=${encodeURIComponent(expected)}`,
        ]}
      >
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await screen.findByText(`sha256:${theDigest}`);
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('preserves special characters in paths across router navigation and link generation', async () => {
    const user = userEvent.setup();
    const writeText = vi
      .spyOn(navigator.clipboard, 'writeText')
      .mockResolvedValue(undefined);
    const specialPath = '@scope/pkg/1.0.0+build 1/foo%2Fbar.tgz';
    let requestedUrl = '';

    server.use(
      http.get('/api/v1/packages/:repository/*', ({ request }) => {
        requestedUrl = new URL(request.url).pathname;
        return HttpResponse.json({
          ...thePackage,
          repository: 'npm-hosted',
          asset_path: specialPath,
          package_name: '@scope/pkg',
          package_version: '1.0.0+build 1',
        });
      })
    );

    render(
      <MemoryRouter
        initialEntries={[
          '/console/packages/npm-hosted/%40scope/pkg/1.0.0%2Bbuild%201/foo%252Fbar.tgz',
        ]}
      >
        <Routes>
          <Route
            path="/console/packages/:repository/*"
            element={<ConsolePackagePage />}
          />
        </Routes>
      </MemoryRouter>
    );

    // The page H1 (from the route) and the Identity Path fact (from
    // the loaded asset) both name the special path, each in its place.
    await waitFor(() =>
      expect(screen.getAllByText(specialPath)).toHaveLength(2)
    );
    expect(
      screen.getByRole('heading', { name: specialPath, level: 1 })
    ).toBeInTheDocument();
    expect(requestedUrl).toBe(
      '/api/v1/packages/npm-hosted/%40scope/pkg/1.0.0%2Bbuild%201/foo%252Fbar.tgz'
    );

    await user.click(screen.getByRole('button', { name: 'Copy link' }));
    const copiedLink = writeText.mock.calls.at(-1)?.[0] ?? '';
    expect(copiedLink).toContain(
      `/console/packages/npm-hosted/%40scope/pkg/1.0.0%2Bbuild%201/foo%252Fbar.tgz?digest=sha256%3A${theDigest}`
    );
  });

  it('names the artifact in the page H1 and the document title once loaded (HSP-549)', async () => {
    render(
      <MemoryRouter
        initialEntries={[
          '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz',
        ]}
      >
        <Routes>
          <Route
            path="/console/packages/:repository/*"
            element={<ConsolePackagePage />}
          />
        </Routes>
      </MemoryRouter>
    );

    expect(
      await screen.findByRole('heading', {
        name: thePackage.asset_path,
        level: 1,
      })
    ).toBeInTheDocument();
    expect(screen.getAllByRole('heading', { level: 1 })).toHaveLength(1);
    // The detail view keeps its own H2 name below the page H1.
    expect(
      await screen.findByRole('heading', {
        name: thePackage.package_name,
        level: 2,
      })
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(document.title).toBe(`${thePackage.asset_path} · Hodei Artifacts`)
    );
    expect(document.title).not.toContain('Asset ·');
  });

  it('announces no interim generic title while the asset loads (HSP-549)', async () => {
    server.use(
      http.get('/api/v1/packages/:repository/*', async () => {
        await new Promise(resolve => setTimeout(resolve, 120));
        return HttpResponse.json(thePackage);
      })
    );
    // As if the reader arrived from the browser screen.
    document.title = 'Browse · Hodei Artifacts';
    render(
      <MemoryRouter
        initialEntries={[
          '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz',
        ]}
      >
        <Routes>
          <Route
            path="/console/packages/:repository/*"
            element={<ConsolePackagePage />}
          />
        </Routes>
      </MemoryRouter>
    );

    // The H1 already names the artifact from the route, while the
    // detail itself is still loading.
    expect(
      await screen.findByRole('heading', {
        name: thePackage.asset_path,
        level: 1,
      })
    ).toBeInTheDocument();
    expect(screen.getByText(/Loading the asset/)).toBeInTheDocument();
    // Neither the previous screen nor a generic asset title announces
    // this screen: the title is neutral until the data arrives.
    expect(document.title).toBe('Hodei Artifacts');
    expect(document.title).not.toContain('Asset ·');

    await waitFor(() =>
      expect(document.title).toBe(`${thePackage.asset_path} · Hodei Artifacts`)
    );
  });

  it('names the requested artifact in the H1 and title when the load fails (HSP-549)', async () => {
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({ message: 'unavailable' }, { status: 503 })
      )
    );
    render(
      <MemoryRouter
        initialEntries={[
          '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz',
        ]}
      >
        <Routes>
          <Route
            path="/console/packages/:repository/*"
            element={<ConsolePackagePage />}
          />
        </Routes>
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expect(
      screen.getByRole('heading', {
        name: thePackage.asset_path,
        level: 1,
      })
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(document.title).toBe(`${thePackage.asset_path} · Hodei Artifacts`)
    );
  });

  it('fails closed when the trust decision changed before revocation', async () => {
    const user = userEvent.setup();
    let packageReads = 0;
    let revokeCalls = 0;

    server.use(
      http.get('/api/v1/packages/:repository/*', () => {
        packageReads += 1;
        const decisionId = packageReads === 1 ? 'decision-1' : 'decision-2';
        return HttpResponse.json({
          ...thePackage,
          trust: {
            state: 'trusted',
            decision: {
              decision_id: decisionId,
              actor: 'hrn:hodei:iam::acme:User/alice',
              granted_at: '2026-11-17T00:00:00Z',
            },
          },
        });
      }),
      http.post('/api/v1/promotions/revoke', () => {
        revokeCalls += 1;
        return HttpResponse.json({ revoked: 1 });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('button', { name: /Revoke/ }));
    await user.type(
      await screen.findByLabelText('Reason'),
      'the trust decision changed'
    );
    const dialog = screen.getByRole('dialog');
    await user.click(within(dialog).getByRole('button', { name: 'Revoke' }));

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The trust decision changed. Reopen the dialog before revoking.'
    );
    expect(revokeCalls).toBe(0);
    expect(screen.getAllByText('decision-2').length).toBeGreaterThan(0);
  });

  it.each([
    {
      label: '403 permission denial',
      status: 403,
      body: { error: 'permission', message: 'forbidden' },
      expectedText: 'You are not allowed to do this',
    },
    {
      label: '409 conflict',
      status: 409,
      body: { error: 'conflict', message: 'conflict' },
      expectedText: 'It already exists',
    },
    {
      label: '422 trust refusal',
      status: 422,
      body: { error: 'refused', message: 'policy refused' },
      expectedText: 'The trust policy did not allow it',
    },
    {
      label: '503 service unavailable',
      status: 503,
      body: { error: 'unavailable', message: 'promotions are not available' },
      expectedText: 'The service cannot answer right now',
    },
  ])(
    'never shows grant or success on $label',
    async ({ status, body, expectedText }) => {
      const user = userEvent.setup();
      server.use(
        http.post('/api/v1/promotions', () =>
          HttpResponse.json(body, { status })
        )
      );

      render(
        <MemoryRouter>
          <PackageDetailView repository="libs" path="requests/2.32.3" />
        </MemoryRouter>
      );

      await user.click(await screen.findByRole('button', { name: /Promote/ }));
      await user.click(await screen.findByRole('button', { name: 'Promote' }));

      expect(await screen.findByRole('alert')).toHaveTextContent(expectedText);
      expect(screen.queryByText('Promotion granted')).not.toBeInTheDocument();
      expect(screen.getByText('Quarantined')).toBeInTheDocument();
      expect(screen.getByRole('dialog')).toBeInTheDocument();
    }
  );

  it.each([403, 409])('resolves citations and clears previous content when the same citation retry returns %s', async (status) => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    let citationRequest: unknown;
    const hostileText = '<img src=x onerror=alert(1)> redacted evidence';
    server.use(
      http.post('/api/v1/investigations', () => HttpResponse.json({
        schema_version: '1', subject, coverage: 'complete',
        findings: [{ kind: 'evidence_backed_claim', statement: 'Recorded evidence', citations: ['opaque/id'], status: 'unverified', basis: 'Recorded' }],
        read_set: { generations: [['graph', 7]], stamps: [{ kind: 'evidence', resource: 'opaque/id', verified_by: 'sha256:abc' }] },
      })),
      http.post('/api/v1/investigations/citations', async ({ request }) => {
        citationRequest = await request.json();
        return HttpResponse.json({
          subject, evidence_id: 'opaque/id', content_state: 'loaded', text: hostileText,
          support_state: 'unknown', provenance: { evidence_type: 'sbom', producer_kind: 'scanner', producer_id: 'accepted-scanner', producer_version: '2', digest: 'sha256:abc', observed_at: '2026-12-12T00:00:00Z', recorded_at: '2026-12-12T00:00:00Z', verification: 'unverified', external_id: null, uri: 'javascript:alert(1)' },
          sources: { feed_revision: null, collector_revision: null, projection_cursor: 7, projection_lag: null },
          limits: ['Projection cursor is an observation, not lag, freshness or completeness.'],
        });
      })
    );
    const view = render(<InvestigationPanel subject={subject} />);
    await user.click(screen.getByRole('button', { name: 'Investigate' }));
    await user.click(await screen.findByRole('button', { name: 'Open evidence opaque/id' }));
    expect(await screen.findByText(hostileText)).toBeInTheDocument();
    expect(citationRequest).toEqual({ subject, evidence_id: 'opaque/id', observed_digest: 'sha256:abc', observed_graph_cursor: 7 });
    const viewer = screen.getByRole('region', { name: 'Citation evidence' });
    expect(within(viewer).getByText('scanner: accepted-scanner')).toBeInTheDocument();
    expect(within(viewer).getAllByText('Unknown')).toHaveLength(4);
    expect(within(viewer).queryByRole('link')).not.toBeInTheDocument();
    expect(view.container.querySelector('img')).toBeNull();
    expect(screen.getByText('Freshness: Unchecked')).toBeInTheDocument();
    server.use(http.post('/api/v1/investigations/citations', () => HttpResponse.json({ error: status === 403 ? 'permission' : 'conflict', message: 'citation unavailable' }, { status })));
    await user.click(screen.getByRole('button', { name: 'Open evidence opaque/id' }));
    await screen.findByText(
      status === 403
        ? /Access to this evidence was not granted\./
        : /Evidence is unavailable\./
    );
    expect(screen.queryByText(hostileText)).not.toBeInTheDocument();
    expect(screen.queryByText('scanner: accepted-scanner')).not.toBeInTheDocument();
    view.rerender(<InvestigationPanel subject={subject.replace('example', 'another')} />);
    expect(screen.queryByRole('region', { name: 'Citation evidence' })).not.toBeInTheDocument();
    expect(screen.queryByText(hostileText)).not.toBeInTheDocument();
  });

  it('investigates the canonical subject from the Evidence tab', async () => {
    const user = userEvent.setup();
    let investigationRequest: unknown;
    server.use(
      http.post('/api/v1/investigations', async ({ request }) => {
        investigationRequest = await request.json();
        return HttpResponse.json({
          schema_version: '1',
          subject: thePackage.capsule.subject,
          findings: [
            {
              kind: 'verified_fact',
              statement: 'Digest evidence is verified.',
              citations: ['ev-1'],
              status: 'verified',
              basis: 'Deterministic check.',
            },
          ],
          coverage: { partial: { omitted: 3 } },
          read_set: { generations: [], stamps: [] },
        });
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Evidence' }));
    await user.click(
      await screen.findByRole('button', { name: 'Investigate' })
    );

    expect(
      await screen.findByText('Digest evidence is verified.')
    ).toBeInTheDocument();
    expect(investigationRequest).toEqual({
      subject: thePackage.capsule.subject,
    });
    expect(
      screen.getByText('Partial coverage (3 omitted)')
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        /Partial coverage: 3 fact\(s\) were omitted by the deployment budget\. This report is not exhaustive\./
      )
    ).toBeInTheDocument();
  });

  it('does not simulate investigation results when the route is unavailable', async () => {
    const user = userEvent.setup();
    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json(
          { error: 'unavailable', message: 'investigation unavailable' },
          { status: 503 }
        )
      )
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Evidence' }));
    await user.click(
      await screen.findByRole('button', { name: 'Investigate' })
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(screen.getByText(/No results were simulated\./)).toBeInTheDocument();
    expect(
      screen.queryByText('Digest evidence is verified.')
    ).not.toBeInTheDocument();
  });

  /** One investigation report, as the service answers it. */
  const investigationReportFor = (subject: string) => ({
    schema_version: '1',
    subject,
    findings: [
      {
        kind: 'verified_fact',
        statement: 'Digest evidence is verified.',
        citations: ['ev-1'],
        status: 'verified',
        basis: 'Deterministic check.',
      },
    ],
    coverage: 'complete',
    read_set: { generations: [], stamps: [] },
  });

  /** Clicks Investigate once the deployment declares the service usable. */
  const clickInvestigateWhenReady = async (
    user: ReturnType<typeof userEvent.setup>
  ) => {
    const button = await screen.findByRole('button', { name: 'Investigate' });
    await waitFor(() => expect(button).not.toBeDisabled());
    await user.click(button);
  };

  it('explains a declared-disabled investigation service before asking and never calls it', async () => {
    let investigationPosts = 0;
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          deployment: {
            investigations: {
              available: false,
              reason:
                'artifact investigations are not configured in this deployment',
            },
          },
          actions: [],
        })
      ),
      http.post('/api/v1/investigations', () => {
        investigationPosts += 1;
        return HttpResponse.json(
          investigationReportFor(thePackage.capsule.subject)
        );
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await userEvent.setup().click(
      await screen.findByRole('tab', { name: 'Evidence' })
    );

    expect(
      await screen.findByTestId('investigation-service-disabled')
    ).toHaveTextContent(
      'artifact investigations are not configured in this deployment'
    );
    // The evidence already read in this tab stays available.
    expect(screen.getByText('Capsule metadata')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Investigate' })).toBeDisabled();
    expect(investigationPosts).toBe(0);
  });

  it('keeps a 405 investigation answer unknown: not disabled, no retry offered, no automatic repetition', async () => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    let investigationPosts = 0;
    server.use(
      http.post('/api/v1/investigations', () => {
        investigationPosts += 1;
        return HttpResponse.json(
          {
            error: 'indeterminate',
            message: 'method not allowed',
            correlation_id: 'req-inv-405',
          },
          { status: 405 }
        );
      })
    );

    render(<InvestigationPanel subject={subject} />);
    await clickInvestigateWhenReady(user);

    expect(await screen.findByTestId('investigation-unknown')).toHaveTextContent(
      'does not prove the service is disabled'
    );
    expect(screen.queryByTestId('investigation-service-disabled')).toBeNull();
    expect(
      screen.queryByRole('button', { name: /Try again/ })
    ).not.toBeInTheDocument();
    expect(investigationPosts).toBe(1);
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    await user.click(
      within(screen.getByTestId('investigation-unknown')).getByRole('button', {
        name: /Copy support summary/,
      })
    );
    expect(writeText).toHaveBeenCalledWith(
      [
        'Hodei console failure',
        'Operation: Investigating the artifact',
        'Status: 405',
        'Reference: req-inv-405',
      ].join('\n')
    );
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: undefined,
    });
  });

  it('tells a denied investigation apart from a missing subject, with its next step and no retry', async () => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    let investigationPosts = 0;
    server.use(
      http.post('/api/v1/investigations', () => {
        investigationPosts += 1;
        return HttpResponse.json(
          { error: 'permission', message: 'denied' },
          { status: 403 }
        );
      })
    );

    render(<InvestigationPanel subject={subject} />);
    await clickInvestigateWhenReady(user);

    expect(await screen.findByTestId('investigation-denied')).toHaveTextContent(
      'Ask an administrator for access to investigate this subject'
    );
    expect(
      screen.queryByRole('button', { name: /Try again/ })
    ).not.toBeInTheDocument();
    expect(investigationPosts).toBe(1);

    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json({ error: 'absence', message: 'absent' }, { status: 404 })
      )
    );
    await clickInvestigateWhenReady(user);

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'There is nothing here'
    );
    expect(
      screen.getByText(/missing data is not a permission refusal/)
    ).toBeInTheDocument();
    expect(screen.queryByTestId('investigation-denied')).toBeNull();
  });

  it('offers a retry only for a transient failure, and the retry reads the report', async () => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    let investigationPosts = 0;
    server.use(
      http.post('/api/v1/investigations', () => {
        investigationPosts += 1;
        return investigationPosts === 1
          ? HttpResponse.json(
              { error: 'unavailable', message: 'cannot answer' },
              { status: 503 }
            )
          : HttpResponse.json(investigationReportFor(subject));
      })
    );

    render(<InvestigationPanel subject={subject} />);
    await clickInvestigateWhenReady(user);

    expect(await screen.findByTestId('investigation-transient')).toHaveTextContent(
      'No results were simulated.'
    );
    await user.click(screen.getByRole('button', { name: /Try again/ }));

    expect(
      await screen.findByText('Digest evidence is verified.')
    ).toBeInTheDocument();
    expect(investigationPosts).toBe(2);
  });

  it('preserves the report already read when a later investigation answers 405', async () => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json(investigationReportFor(subject))
      )
    );

    render(<InvestigationPanel subject={subject} />);
    await clickInvestigateWhenReady(user);
    expect(
      await screen.findByText('Digest evidence is verified.')
    ).toBeInTheDocument();

    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json(
          { error: 'indeterminate', message: 'method not allowed' },
          { status: 405 }
        )
      )
    );
    await clickInvestigateWhenReady(user);

    expect(await screen.findByTestId('investigation-unknown')).toBeInTheDocument();
    expect(screen.getByText('Digest evidence is verified.')).toBeInTheDocument();
    expect(screen.getByText('Deterministic check.')).toBeInTheDocument();
  });

  it('keeps a 501 freshness answer unknown and preserves the report', async () => {
    const user = userEvent.setup();
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    let freshnessPosts = 0;
    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json(investigationReportFor(subject))
      ),
      http.post('/api/v1/investigations/freshness', () => {
        freshnessPosts += 1;
        return HttpResponse.json(
          { error: 'unavailable', message: 'not implemented' },
          { status: 501 }
        );
      })
    );

    render(<InvestigationPanel subject={subject} />);
    await clickInvestigateWhenReady(user);
    expect(
      await screen.findByText('Digest evidence is verified.')
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Check freshness' }));

    expect(
      await screen.findByTestId('investigation-freshness-unknown')
    ).toHaveTextContent('does not prove the service is disabled');
    expect(screen.getByText('Digest evidence is verified.')).toBeInTheDocument();
    expect(freshnessPosts).toBe(1);
  });

  it('shows unchecked freshness initially and sends the exact subject and read_set verbatim for current/stale/unknown verdicts', async () => {
    const user = userEvent.setup();
    const verbatimReadSet = {
      generations: [
        ['evidence', 7],
        ['relations', 12],
      ],
      stamps: [
        { kind: 'evidence', resource: 'ev-1', verified_by: 'sha256:111' },
        { kind: 'relation', resource: 'rel-9', verified_by: 'gen:12' },
      ],
    };
    const freshnessRequests: unknown[] = [];
    let verdictQueue: Array<Record<string, unknown>> = [
      { status: 'current' },
      {
        status: 'stale',
        changed: [
          {
            source: 'evidence',
            kind: 'evidence',
            resource: 'ev-1',
            evidence: 'sha256:999',
            what: 'changed',
          },
        ],
      },
      {
        status: 'unknown',
        reason: 'evidence store timed out',
      },
    ];

    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json({
          schema_version: '1',
          subject: thePackage.capsule.subject,
          findings: [
            {
              kind: 'verified_fact',
              statement: 'The digest matches the recorded evidence.',
              citations: ['ev-1'],
              status: 'verified',
              basis: 'Deterministic check against read-set stamps.',
            },
          ],
          coverage: 'complete',
          read_set: verbatimReadSet,
        })
      ),
      http.post('/api/v1/investigations/freshness', async ({ request }) => {
        freshnessRequests.push(await request.json());
        const next = verdictQueue[0];
        verdictQueue = verdictQueue.slice(1);
        return HttpResponse.json(next);
      })
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Evidence' }));
    await user.click(
      await screen.findByRole('button', { name: 'Investigate' })
    );

    // AC3: Unchecked report is never presented as current.
    expect(await screen.findByText('Freshness: Unchecked')).toBeInTheDocument();
    expect(screen.queryByText('Freshness: Current')).not.toBeInTheDocument();

    // AC1 + AC2 (current): Verbatim subject and read_set sent on demand.
    await user.click(screen.getByRole('button', { name: 'Check freshness' }));

    await waitFor(() =>
      expect(freshnessRequests[0]).toEqual({
        subject: thePackage.capsule.subject,
        read_set: verbatimReadSet,
      })
    );
    expect(await screen.findByText('Freshness: Current')).toBeInTheDocument();
    expect(
      screen.getByText(/recorded read-set still matches the current sources/i)
    ).toBeInTheDocument();

    // AC2 (stale): Distinct state with changed references.
    await user.click(screen.getByRole('button', { name: 'Check freshness' }));
    expect(await screen.findByText('Freshness: Stale')).toBeInTheDocument();
    expect(
      screen.getByText(
        /\[changed\] evidence ev-1 \(source: evidence, evidence: sha256:999\)/
      )
    ).toBeInTheDocument();

    // AC2 (unknown): Distinct state with reason, never presented as current.
    await user.click(screen.getByRole('button', { name: 'Check freshness' }));
    expect(await screen.findByText('Freshness: Unknown')).toBeInTheDocument();
    expect(screen.getByText('evidence store timed out')).toBeInTheDocument();
    expect(screen.queryByText('Freshness: Current')).not.toBeInTheDocument();
  });

  it('preserves the existing report and shows the failure when freshness check fails', async () => {
    const user = userEvent.setup();
    server.use(
      http.post('/api/v1/investigations', () =>
        HttpResponse.json({
          schema_version: '1',
          subject: thePackage.capsule.subject,
          findings: [
            {
              kind: 'verified_fact',
              statement: 'Preserved finding statement.',
              citations: ['ev-1'],
              status: 'verified',
              basis: 'Preserved basis.',
            },
          ],
          coverage: 'complete',
          read_set: {
            generations: [['evidence', 1]],
            stamps: [
              { kind: 'evidence', resource: 'ev-1', verified_by: 'sha256:111' },
            ],
          },
        })
      ),
      http.post('/api/v1/investigations/freshness', () =>
        HttpResponse.json(
          {
            error: 'unavailable',
            message: 'freshness store unreachable',
          },
          { status: 503 }
        )
      )
    );

    render(
      <MemoryRouter>
        <PackageDetailView repository="libs" path="requests/2.32.3" />
      </MemoryRouter>
    );

    await user.click(await screen.findByRole('tab', { name: 'Evidence' }));
    await user.click(
      await screen.findByRole('button', { name: 'Investigate' })
    );
    expect(
      await screen.findByText('Preserved finding statement.')
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Check freshness' }));

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(
      screen.getByText(/existing investigation report is preserved above/i)
    ).toBeInTheDocument();
    expect(screen.getByText('Freshness: Unchecked')).toBeInTheDocument();
    expect(screen.queryByText('Freshness: Current')).not.toBeInTheDocument();
    expect(
      screen.getByText('Preserved finding statement.')
    ).toBeInTheDocument();
    expect(screen.getByText('Preserved basis.')).toBeInTheDocument();
  });
});
