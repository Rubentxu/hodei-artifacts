/**
 * The capability explorer against the answer of the API.
 *
 * The fixture mirrors what `GET /api/v1/capabilities` declares today:
 * the complete matrix of declared formats and modalities, with the cells
 * the release refuses (the seeded hub of hf, the group of terraform and
 * of galaxy, and the proxy and the group of the experimental apm) and
 * one degraded cell (the terraform provider mirror without signing
 * keys). Everything the view shows is derived from the fixture, so a
 * format the API adds is a change of the fixture — never of the
 * component.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import type { Capabilities, ModeCapability } from '../../api/types';
import { CapabilityExplorer } from '../../components/CapabilityExplorer';

const DECLARED_FORMATS = [
  'raw',
  'oci',
  'maven2',
  'npm',
  'pypi',
  'cargo',
  'nuget',
  'go',
  'helm',
  'apt',
  'rpm',
  'terraform',
  'conan',
  'galaxy',
  'hf',
  'apm',
] as const;

const MODES = ['hosted', 'proxy', 'group'] as const;

/** The cells this release refuses to declare, with the refusal note. */
const UNSUPPORTED_NOTES: Record<string, string> = {
  'hf:hosted':
    'hf is read-only seeded content, not a declarable repository modality: there is no API ingestion (the proxy is the only modality that can be created)',
  'hf:group':
    'hf has no group modality: the composition of a resolution across members is not proven with the real client',
  'terraform:group':
    'terraform has no group modality: modules are hosted and providers are mirrored via proxy',
  'galaxy:group':
    'galaxy serves hosted and proxy; the group waits for real-client validation',
  'apm:proxy':
    'experimental format: apm serves hosted only; proxy and group wait for real-client validation',
  'apm:group':
    'experimental format: apm serves hosted only; proxy and group wait for real-client validation',
};

/** Cells accredited by protocol-level suites only. */
const PROTOCOL_ONLY = new Set([
  'pypi:proxy',
  'nuget:proxy',
  'go:proxy',
  'apt:proxy',
  'apt:group',
  'rpm:proxy',
]);

const DIALECTS: Record<string, string> = {
  raw: 'raw-http',
  oci: 'oci-distribution',
  maven2: 'maven2-http',
  npm: 'npm-registry',
  pypi: 'pypi-simple',
  cargo: 'cargo-sparse-index',
  nuget: 'nuget-v3',
  go: 'goproxy',
  helm: 'helm-classic-index',
  apt: 'debian-apt',
  rpm: 'rpm-repomd',
  conan: 'conan-v2',
  galaxy: 'ansible-galaxy-v3',
  hf: 'hf-hub-proxy',
  apm: 'apm-registry',
};

/**
 * The dialect of the cells the release refuses to declare: the refusal
 * still names the wire the cell would have spoken.
 */
const REFUSED_DIALECTS: Record<string, string> = {
  'hf:hosted': 'hf-hub-seeded-readonly',
  'hf:group': 'hf-group-unsupported',
  'apm:proxy': 'apm-registry',
  'apm:group': 'apm-registry',
};

const requiresOf = (format: string, mode: string): string[] => {
  const requires: string[] = [];
  if (mode === 'proxy') {
    requires.push('proxy');
  }
  if (format === 'apt' && mode === 'group') {
    requires.push('apt_snapshots');
  }
  if (format === 'rpm' && mode === 'proxy') {
    requires.push('rpm_snapshots');
  }
  if (format === 'terraform' && mode === 'proxy') {
    requires.push('signed_urls');
  }
  return requires;
};

const SIGNED_URLS_REASON =
  'no signing key is configured in [signing]; terraform provider mirror archive URLs require signing keys';

const CONFORMANCE: Record<string, ModeCapability['conformance']> = {
  'maven2:hosted': {
    deployment_commit: 'abc1234',
    verified: true,
    status: 'verified',
    cases: [
      {
        suite: 'hsp140_maven2',
        case: 'mvn_deploy_and_resolve',
        client: 'mvn',
        modality: 'hosted',
        status: 'verified',
        client_version: 'maven 3.9.9',
        route: '/repository/maven-releases',
      },
    ],
  },
  'npm:proxy': {
    deployment_commit: 'abc1234',
    verified: false,
    status: 'unverified',
    reason:
      'no conformance execution report is recorded in this deployment: the cases are declared, not observed here',
    cases: [
      {
        suite: 'hsp210_npm',
        case: 'npm_proxy_install',
        client: 'npm',
        modality: 'proxy',
        status: 'unverified',
        reason: 'the case was never run on this deployment',
      },
    ],
  },
};

/** One cell of the matrix, as the registry of the release declares it. */
const operationOf = (
  format: string,
  mode: string,
  degradedReasons: Record<string, string>
): ModeCapability => {
  const key = `${format}:${mode}`;
  const note = UNSUPPORTED_NOTES[key];
  const unsupported = note !== undefined;
  const degradedReason = degradedReasons[key];
  const accreditation = unsupported
    ? 'not_supported'
    : PROTOCOL_ONLY.has(key)
      ? 'protocol_only'
      : 'native_client';
  const dialect = unsupported
    ? (REFUSED_DIALECTS[key] ?? 'unsupported')
    : format === 'terraform'
      ? mode === 'proxy'
        ? 'terraform-provider-network-mirror'
        : 'terraform-module-registry'
      : (DIALECTS[format] ?? `${format}-wire`);
  return {
    mode,
    dialect,
    declarable: !unsupported,
    served: !unsupported && degradedReason === undefined,
    accreditation,
    accredited_with_native_client: accreditation === 'native_client',
    requires: requiresOf(format, mode),
    unavailable_reason: degradedReason,
    note,
    conformance: CONFORMANCE[key],
  };
};

/**
 * The capabilities answer of a fully wired deployment, with the cells
 * whose dependencies are missing said honestly as degraded.
 */
const capabilitiesPayload = (
  degradedReasons: Record<string, string> = {},
  extraFormats: Array<{ name: string; operations: ModeCapability[] }> = []
): Capabilities => {
  const declared = [...DECLARED_FORMATS, ...extraFormats.map(f => f.name)].map(
    name => {
      const extra = extraFormats.find(format => format.name === name);
      const operations = extra
        ? extra.operations
        : MODES.map(mode => operationOf(name, mode, degradedReasons));
      return {
        name,
        modes: operations
          .filter(operation => operation.served)
          .map(operation => operation.mode),
        operations,
      };
    }
  );
  const formats = declared
    .map(format => ({
      name: format.name,
      modes: format.modes,
      operations: format.operations.filter(operation => operation.served),
    }))
    .filter(format => format.modes.length > 0);
  return {
    formats,
    declared_formats: declared,
    deployment: {
      repository_creation: { available: true },
      proxy: { available: true },
      apt_snapshots: { available: true },
      rpm_snapshots: { available: true },
      signed_urls: {
        available: !('terraform:proxy' in degradedReasons),
        reason: degradedReasons['terraform:proxy'],
      },
    },
    public_base_url: 'https://artifacts.example.com',
  };
};

const renderExplorer = () => render(<CapabilityExplorer />);

const rowOf = (format: string, mode: string) =>
  screen.getByTestId(`capability-cell-${format}-${mode}`);

describe('CapabilityExplorer', () => {
  beforeEach(() => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(capabilitiesPayload())
      )
    );
  });

  it('shows the complete matrix of every cell the API declares', async () => {
    renderExplorer();

    expect(await screen.findByRole('table')).toBeInTheDocument();
    expect(screen.getByTestId('capability-summary')).toHaveTextContent(
      '48 cells: 42 served · 0 unavailable · 6 not supported'
    );
    expect(screen.getByText('Showing 48 of 48 cells')).toBeInTheDocument();
    // One header row plus every declared cell.
    const rows = within(screen.getByRole('table')).getAllByRole('row');
    expect(rows).toHaveLength(49);
    for (const format of DECLARED_FORMATS) {
      expect(rowOf(format, 'hosted')).toBeInTheDocument();
    }
    // The conan group is served: the release composes the members of the
    // account and every revision comes from the member that owns it.
    const conanGroup = rowOf('conan', 'group');
    expect(within(conanGroup).getByText('Served')).toBeInTheDocument();
    expect(within(conanGroup).getByText('conan-v2')).toBeInTheDocument();
    // The helm group is served too: the group composes the index of its
    // members and every chart version belongs to one of them.
    const helmGroup = rowOf('helm', 'group');
    expect(within(helmGroup).getByText('Served')).toBeInTheDocument();
    expect(within(helmGroup).getByText('helm-classic-index')).toBeInTheDocument();
  });

  it('keeps served, protocol-only, and observed verification apart', async () => {
    renderExplorer();

    const mavenHosted = await screen.findByTestId(
      'capability-cell-maven2-hosted'
    );
    expect(within(mavenHosted).getByText('Served')).toBeInTheDocument();
    expect(
      within(mavenHosted).getByText('Native client accredited')
    ).toBeInTheDocument();
    expect(
      within(mavenHosted).getByText('Verified (observed)')
    ).toBeInTheDocument();
    // The observed verification names the build it was asked about.
    expect(within(mavenHosted).getByText('abc1234')).toBeInTheDocument();

    const pypiProxy = screen.getByTestId('capability-cell-pypi-proxy');
    expect(within(pypiProxy).getByText('Served')).toBeInTheDocument();
    expect(
      within(pypiProxy).getByText('Protocol only (no native client)')
    ).toBeInTheDocument();
    // Declared is not observed: a protocol-only cell with no conformance
    // report never renders as verified on this deployment.
    expect(
      within(pypiProxy).queryByText('Verified (observed)')
    ).not.toBeInTheDocument();
    expect(
      within(pypiProxy).getByText('No observation reported')
    ).toBeInTheDocument();

    const npmProxy = screen.getByTestId('capability-cell-npm-proxy');
    const unverified = within(npmProxy).getByText('Unverified');
    const reasonId = unverified.getAttribute('aria-describedby');
    expect(reasonId).toBeTruthy();
    expect(document.getElementById(reasonId ?? '')?.textContent).toContain(
      'no conformance execution report is recorded in this deployment'
    );
  });

  it('names the reason of an unsupported format and ties it to its badge', async () => {
    renderExplorer();

    const hfHosted = await screen.findByTestId('capability-cell-hf-hosted');
    // The refusal is said twice in the row, as the operational state and
    // as the declared accreditation; only the state badge carries the
    // reason.
    const notSupportedBadges = within(hfHosted).getAllByText('Not supported');
    expect(notSupportedBadges).toHaveLength(2);
    const badge = notSupportedBadges.find(
      candidate => candidate.getAttribute('aria-describedby') !== null
    );
    expect(badge).toBeDefined();
    const reasonId = badge?.getAttribute('aria-describedby');
    expect(reasonId).toBeTruthy();
    expect(document.getElementById(reasonId ?? '')?.textContent).toContain(
      'hf is read-only seeded content'
    );
    // A refused cell offers nothing the API would refuse back.
    expect(within(hfHosted).queryByRole('button')).not.toBeInTheDocument();
  });

  it('shows a degraded cell with its missing dependency and no creation offer', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          capabilitiesPayload({ 'terraform:proxy': SIGNED_URLS_REASON })
        )
      )
    );
    renderExplorer();

    expect(await screen.findByTestId('capability-summary')).toHaveTextContent(
      '48 cells: 41 served · 1 unavailable · 6 not supported'
    );

    const terraformProxy = screen.getByTestId(
      'capability-cell-terraform-proxy'
    );
    const badge = within(terraformProxy).getByText('Unavailable (deployment)');
    const reasonId = badge.getAttribute('aria-describedby');
    expect(reasonId).toBeTruthy();
    expect(document.getElementById(reasonId ?? '')?.textContent).toBe(
      SIGNED_URLS_REASON
    );
    expect(
      within(terraformProxy).queryByRole('button')
    ).not.toBeInTheDocument();
  });

  it('filters by format, modality and status', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          capabilitiesPayload({ 'terraform:proxy': SIGNED_URLS_REASON })
        )
      )
    );
    const user = userEvent.setup();
    renderExplorer();

    const formatFilter = await screen.findByRole('combobox', {
      name: 'Filter by format',
    });
    const modeFilter = screen.getByRole('combobox', {
      name: 'Filter by modality',
    });
    const statusFilter = screen.getByRole('combobox', {
      name: 'Filter by status',
    });

    await user.selectOptions(formatFilter, 'rpm');
    expect(screen.getByText('Showing 3 of 48 cells')).toBeInTheDocument();
    expect(rowOf('rpm', 'hosted')).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-cell-raw-hosted')
    ).not.toBeInTheDocument();

    await user.selectOptions(formatFilter, 'all');
    await user.selectOptions(modeFilter, 'proxy');
    expect(screen.getByText('Showing 16 of 48 cells')).toBeInTheDocument();

    await user.selectOptions(statusFilter, 'degraded');
    expect(screen.getByText('Showing 1 of 48 cells')).toBeInTheDocument();
    expect(
      screen.getByTestId('capability-cell-terraform-proxy')
    ).toBeInTheDocument();

    // Filters combine: the only degraded terraform cell is the proxy one.
    await user.selectOptions(formatFilter, 'terraform');
    expect(screen.getByText('Showing 1 of 48 cells')).toBeInTheDocument();

    await user.selectOptions(modeFilter, 'all');
    await user.selectOptions(statusFilter, 'all');
    // With the modality filter lifted, terraform owns three cells:
    // hosted served, proxy degraded, group refused.
    expect(screen.getByText('Showing 3 of 48 cells')).toBeInTheDocument();
    expect(rowOf('terraform', 'hosted')).toBeInTheDocument();
    expect(rowOf('terraform', 'proxy')).toBeInTheDocument();
    expect(rowOf('terraform', 'group')).toBeInTheDocument();

    await user.selectOptions(formatFilter, 'hf');
    await user.selectOptions(statusFilter, 'served');
    expect(screen.getByText('Showing 1 of 48 cells')).toBeInTheDocument();
    expect(rowOf('hf', 'proxy')).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-cell-raw-hosted')
    ).not.toBeInTheDocument();
  });

  it('filters every unsupported cell out with the status filter', async () => {
    const user = userEvent.setup();
    renderExplorer();

    const statusFilter = await screen.findByRole('combobox', {
      name: 'Filter by status',
    });
    await user.selectOptions(statusFilter, 'unsupported');
    expect(screen.getByText('Showing 6 of 48 cells')).toBeInTheDocument();
    expect(rowOf('hf', 'hosted')).toBeInTheDocument();
    expect(rowOf('hf', 'group')).toBeInTheDocument();
    expect(rowOf('terraform', 'group')).toBeInTheDocument();
    expect(rowOf('galaxy', 'group')).toBeInTheDocument();
    expect(rowOf('apm', 'proxy')).toBeInTheDocument();
    expect(rowOf('apm', 'group')).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-cell-raw-hosted')
    ).not.toBeInTheDocument();
  });

  it('offers creation and a client example on a served cell, with prefill and without tokens', async () => {
    const user = userEvent.setup();
    renderExplorer();

    const createButton = await screen.findByRole('button', {
      name: 'Create a proxy npm repository',
    });
    await user.click(createButton);

    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByRole('combobox')).toHaveValue('npm');
    expect(within(dialog).getByRole('radio', { name: /Proxy/ })).toBeChecked();

    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );

    await user.click(
      screen.getByRole('button', {
        name: 'Show a client connection example for npm proxy',
      })
    );
    const connectDialog = await screen.findByRole('dialog');
    const text = connectDialog.textContent ?? '';
    expect(text).toContain('https://artifacts.example.com/npm/my-repository');
    expect(text).toContain('${HODEI_TOKEN}');
    expect(text).not.toMatch(/Bearer [A-Za-z0-9._-]{16,}/);
  });

  it('degrades the client example honestly when the format has no recipe', async () => {
    const user = userEvent.setup();
    renderExplorer();

    await user.click(
      await screen.findByRole('button', {
        name: 'Show a client connection example for terraform hosted',
      })
    );
    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(
        'No native client instructions are available for this repository format.'
      )
    ).toBeInTheDocument();
  });

  it('adds a row and a filter option for a format the API newly declares', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          capabilitiesPayload({}, [
            {
              name: 'swift',
              operations: [
                {
                  mode: 'hosted',
                  dialect: 'swift-registry',
                  declarable: true,
                  served: true,
                  accreditation: 'protocol_only',
                  accredited_with_native_client: false,
                  requires: [],
                },
                {
                  mode: 'proxy',
                  dialect: 'unsupported',
                  declarable: false,
                  served: false,
                  accreditation: 'not_supported',
                  accredited_with_native_client: false,
                  requires: [],
                },
                {
                  mode: 'group',
                  dialect: 'unsupported',
                  declarable: false,
                  served: false,
                  accreditation: 'not_supported',
                  accredited_with_native_client: false,
                  requires: [],
                },
              ],
            },
          ])
        )
      )
    );
    const user = userEvent.setup();
    renderExplorer();

    expect(
      await screen.findByText('Showing 51 of 51 cells')
    ).toBeInTheDocument();
    expect(
      screen.getByTestId('capability-cell-swift-hosted')
    ).toBeInTheDocument();

    const formatFilter = screen.getByRole('combobox', {
      name: 'Filter by format',
    });
    expect(
      within(formatFilter).getByRole('option', { name: 'swift' })
    ).toBeInTheDocument();
    await user.selectOptions(formatFilter, 'swift');
    expect(screen.getByText('Showing 3 of 51 cells')).toBeInTheDocument();
  });

  it('says what happened when the capabilities cannot be loaded', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          {
            error: 'unavailable',
            message: 'the capabilities are not available',
          },
          { status: 503 }
        )
      )
    );
    renderExplorer();

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The service cannot answer right now'
    );
    expect(screen.queryByRole('table')).not.toBeInTheDocument();
  });
});
