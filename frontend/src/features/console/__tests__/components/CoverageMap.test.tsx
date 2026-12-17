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
import { screen, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { render } from '@/shared/test/test-utils';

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
});
