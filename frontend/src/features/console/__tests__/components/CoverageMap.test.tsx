/**
 * The console coverage map as rendered.
 *
 * The map is the registry read aloud: one row per area, the badge of
 * its treatment with the reason tied to it, and a link exactly where
 * the registry claims a screen. An API-only row offers nothing to
 * click — its reason is the destination — so the assertion that
 * matters most here is the absence of a link on those rows.
 */

import { MemoryRouter } from 'react-router-dom';
import { http, HttpResponse } from 'msw';
import { screen, within } from '@testing-library/react';
import { beforeEach, describe, expect, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import { useAuthStore } from '@/shared/stores/auth.store';

import { CoverageMap } from '../../components/CoverageMap';
import {
  COVERAGE_MAP,
  COVERAGE_TREATMENT_LABELS,
  countCoverageByTreatment,
} from '../../lib/coverageMap';

const renderMap = () =>
  render(
    <MemoryRouter>
      <CoverageMap />
    </MemoryRouter>
  );

beforeEach(() => {
  useAuthStore.setState({
    administrativeCapability: 'granted',
    token: 'coverage-map-test-token',
    isAuthenticated: true,
  });
});

/** A complete capabilities answer with the two panel features as given. */
const capabilitiesAnswer = (offered: {
  investigations: boolean;
  trustedPublishers: boolean;
}) => ({
  formats: [],
  declared_formats: [],
  profiles: [],
  deployment: {
    investigations: { available: offered.investigations },
    trusted_publishers: { available: offered.trustedPublishers },
  },
  actions: [],
});

const rowOf = (id: string) => screen.getByTestId(`coverage-${id}`);

describe('CoverageMap', () => {
  it('renders one row per declared area, with its treatment badge and reason', () => {
    renderMap();

    const counts = countCoverageByTreatment();
    expect(screen.getByTestId('coverage-summary')).toHaveTextContent(
      `${COVERAGE_MAP.length} areas: ${counts['in-console']} in the console`
    );
    expect(screen.getByTestId('coverage-summary')).toHaveTextContent(
      `${counts['requires-administration']} requires administration`
    );
    expect(screen.getByTestId('coverage-summary')).toHaveTextContent(
      `${counts['api-only']} API only`
    );

    for (const area of COVERAGE_MAP) {
      const row = rowOf(area.id);
      expect(within(row).getByText(area.label)).toBeInTheDocument();
      expect(
        within(row).getByText(COVERAGE_TREATMENT_LABELS[area.treatment])
      ).toBeInTheDocument();
      expect(within(row).getByText(area.reason)).toBeInTheDocument();
    }
  });

  it('links every in-console and requires-administration row to its real screen', () => {
    renderMap();

    for (const area of COVERAGE_MAP) {
      if (area.treatment === 'api-only') {
        expect(
          within(rowOf(area.id)).queryByRole('link'),
          `${area.id} must not link anywhere`
        ).not.toBeInTheDocument();
        continue;
      }
      const link = within(rowOf(area.id)).getByRole('link', {
        name: area.linkLabel,
      });
      expect(link).toHaveAttribute('href', area.link);
    }
  });

  it('declares trusted publishers in the console, linked to the repository card', () => {
    renderMap();

    const row = rowOf('trusted-publishers');
    expect(within(row).getByText('In the console')).toBeInTheDocument();
    expect(
      within(row).getByRole('link', { name: 'Open Repositories' })
    ).toHaveAttribute('href', '/console/repositories');
  });

  it('declares the publisher exchange API-only by design, with no link', () => {
    renderMap();

    const row = rowOf('publishers-exchange');
    expect(within(row).getByText('API only')).toBeInTheDocument();
    expect(within(row).getByText(/by design/)).toBeInTheDocument();
    expect(within(row).queryByRole('link')).not.toBeInTheDocument();
  });

  it('names MCP and metrics as API-only by design', () => {
    renderMap();

    expect(rowOf('mcp')).toHaveTextContent('API only by design');
    expect(rowOf('metrics')).toHaveTextContent('API only by design');
  });

  it('declares administration as requiring administration and linking to /admin', () => {
    renderMap();

    const row = rowOf('administration');
    expect(
      within(row).getByText('Requires administration')
    ).toBeInTheDocument();
    expect(
      within(row).getByRole('link', { name: 'Open Administration' })
    ).toHaveAttribute('href', '/admin');
  });

  it('does not link a screen this deployment does not offer, and says why', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          capabilitiesAnswer({ investigations: true, trustedPublishers: false })
        )
      )
    );
    renderMap();

    const row = rowOf('trusted-publishers');
    expect(
      await within(row).findByText(/Not offered by this deployment/)
    ).toBeInTheDocument();
    expect(row).toHaveAttribute('data-availability', 'cannot-open');
    expect(within(row).queryByRole('link')).not.toBeInTheDocument();
    // The screen existing in the product is still stated: the badge
    // is the treatment, the note is this installation's verdict.
    expect(within(row).getByText('In the console')).toBeInTheDocument();
  });

  it('names what is missing when the capabilities answer cannot be read', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({ error: 'unavailable' }, { status: 503 })
      )
    );
    renderMap();

    const row = rowOf('investigations');
    expect(
      await within(row).findByText(/could not be read/)
    ).toBeInTheDocument();
    expect(row).toHaveAttribute('data-availability', 'unconfirmed');
    // On doubt the screen still opens and declares its own state
    // there, so the link stays — with the doubt declared beside it.
    expect(
      within(row).getByRole('link', {
        name: 'Open an artifact from Artifacts',
      })
    ).toBeInTheDocument();
  });

  it('closes administration for a refused account but keeps direct IAM open', () => {
    useAuthStore.setState({ administrativeCapability: 'denied' });
    renderMap();

    const administration = rowOf('administration');
    expect(administration).toHaveAttribute('data-availability', 'cannot-open');
    expect(within(administration).queryByRole('link')).not.toBeInTheDocument();
    expect(
      within(administration).getByTestId('coverage-administration-availability')
    ).toHaveTextContent(/session stays open/);

    // Access Policies is decided in place by the service: a
    // principal without general administration admission can still
    // open it directly, and the map does not claim otherwise.
    const iam = rowOf('iam-policies');
    expect(
      within(iam).getByRole('link', { name: 'Open Access Policies' })
    ).toHaveAttribute('href', '/settings/policies');
    expect(
      within(iam).getByText(/service decides each operation/)
    ).toBeInTheDocument();
  });

  it('names the served operations of an API-only area without inventing a screen', () => {
    renderMap();

    const row = rowOf('mcp');
    expect(
      within(row).getByText(/POST \/api\/v1\/mcp\/tools/)
    ).toBeInTheDocument();
    expect(within(row).queryByRole('link')).not.toBeInTheDocument();
  });
});
