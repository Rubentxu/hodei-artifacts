/**
 * The capability explorer against the answer of the API.
 *
 * The fixture mirrors what `GET /api/v1/capabilities` declares today:
 * the complete matrix of declared formats and modalities, with the cells
 * the release refuses (the group of hf and the group of terraform) and
 * the degraded cells (the ones that need signing keys when the
 * deployment has none). Everything the view shows is derived from the
 * fixture, so a format the API adds is a change of the fixture — never
 * of the component.
 *
 * The fixture is a hand-maintained mirror of the release: the cells
 * it serves are the ones `RepositoryFormat::serves_modes` serves
 * (`crates/hodei-catalog/src/model.rs`), so the counts derived from
 * its arrays cannot catch a cell that exists only on the server. The
 * surface oracle for that case remains the Rust contract suite
 * `hsp457_1_route_catalog_contract`; no new source is invented here.
 * The one number written by hand is the pin of prior recipe
 * modalities in the walk test, and it is a requirement to conserve
 * (the acceptance criterion), not a measurement of this fixture.
 */

import { http, HttpResponse } from 'msw';
import { MemoryRouter } from 'react-router-dom';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, expectTypeOf, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import { useAuthStore } from '@/shared/stores/auth.store';
import type { paths } from '@/shared/types/api-contract.generated';

import type { capabilities } from '../../api/consoleApi';
import type { Capabilities, ModeCapability } from '../../api/types';
import { CapabilityExplorer } from '../../components/CapabilityExplorer';

type CanonicalCapabilitiesResponse =
  paths['/api/v1/capabilities']['get']['responses'][200]['content']['application/json'];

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

/**
 * The cells this release refuses to declare, with the refusal note.
 *
 * This list is the one truth about the refused cells, and the release
 * decides what belongs in it: a cell the release serves is not here,
 * and the note of a refused cell says why the release does not serve
 * it.
 */
const UNSUPPORTED_NOTES: Record<string, string> = {
  'hf:group':
    'hf has no group modality: the composition of a resolution across members is not proven with the real client',
  'terraform:group':
    'terraform has no group modality: modules are hosted and providers are mirrored via proxy',
};

/**
 * Cells accredited by protocol-level suites only.
 *
 * The registry derives the accreditation of a cell out of the client
 * its cases drive: a cell whose cases drive the real client of its
 * format is accredited by a native client, and a cell whose cases only
 * exercise the wire is accredited by the protocol alone.
 */
const PROTOCOL_ONLY = new Set([
  'apt:group',
  'apt:proxy',
  'go:proxy',
  'maven2:proxy',
  'npm:proxy',
  'nuget:proxy',
  'pypi:proxy',
  'rpm:proxy',
]);

/**
 * The dialect every served cell speaks.
 *
 * The dialect belongs to the cell and not to the format: terraform
 * speaks the module registry in its hosted cell and the provider
 * network mirror in its proxy one, so the entry is per cell. The guard
 * ties every entry to the dialect the release names for that very
 * cell, so a cell that speaks another dialect cannot hide behind a
 * cell that speaks the right one.
 */
const CELL_DIALECTS: Record<string, string> = {
  'raw:hosted': 'raw-http',
  'raw:proxy': 'raw-http',
  'raw:group': 'raw-http',
  'oci:hosted': 'oci-distribution',
  'oci:proxy': 'oci-distribution',
  'oci:group': 'oci-distribution',
  'maven2:hosted': 'maven2-http',
  'maven2:proxy': 'maven2-http',
  'maven2:group': 'maven2-http',
  'npm:hosted': 'npm-registry',
  'npm:proxy': 'npm-registry',
  'npm:group': 'npm-registry',
  'pypi:hosted': 'pypi-simple',
  'pypi:proxy': 'pypi-simple',
  'pypi:group': 'pypi-simple',
  'cargo:hosted': 'cargo-sparse-index',
  'cargo:proxy': 'cargo-sparse-index',
  'cargo:group': 'cargo-sparse-index',
  'nuget:hosted': 'nuget-v3',
  'nuget:proxy': 'nuget-v3',
  'nuget:group': 'nuget-v3',
  'go:hosted': 'goproxy',
  'go:proxy': 'goproxy',
  'go:group': 'goproxy',
  'helm:hosted': 'helm-classic-index',
  'helm:proxy': 'helm-classic-index',
  'helm:group': 'helm-classic-index',
  'apt:hosted': 'debian-apt',
  'apt:proxy': 'debian-apt',
  'apt:group': 'debian-apt',
  'rpm:hosted': 'rpm-repomd',
  'rpm:proxy': 'rpm-repomd',
  'rpm:group': 'rpm-repomd',
  'terraform:hosted': 'terraform-module-registry',
  'terraform:proxy': 'terraform-provider-network-mirror',
  'conan:hosted': 'conan-v2',
  'conan:proxy': 'conan-v2',
  'conan:group': 'conan-v2',
  'galaxy:hosted': 'ansible-galaxy-v3',
  'galaxy:proxy': 'ansible-galaxy-v3',
  'galaxy:group': 'ansible-galaxy-v3',
  'hf:hosted': 'hf-hub-hosted',
  'hf:proxy': 'hf-hub-proxy',
  'apm:hosted': 'apm-registry',
  'apm:proxy': 'apm-registry',
  'apm:group': 'apm-registry',
};

/**
 * The dialect of the cells the release refuses to declare: the refusal
 * still names the wire the cell would have spoken.
 */
const REFUSED_DIALECTS: Record<string, string> = {
  'hf:group': 'hf-group-unsupported',
};

/**
 * The deployment features every served cell needs.
 *
 * Only the cells that need something have an entry: a cell that needs
 * nothing has an empty list, and the guard reads it as such. The list
 * is the one the API answers, and the guard ties it to the API so that
 * the two cannot drift apart.
 */
const CELL_REQUIRES: Record<string, string[]> = {
  'raw:proxy': ['proxy'],
  'oci:proxy': ['proxy'],
  'maven2:proxy': ['proxy'],
  'npm:proxy': ['proxy'],
  'pypi:proxy': ['proxy'],
  'cargo:proxy': ['proxy'],
  'nuget:proxy': ['proxy'],
  'go:proxy': ['proxy'],
  'helm:proxy': ['proxy'],
  'apt:proxy': ['proxy'],
  'apt:group': ['apt_snapshots'],
  'rpm:proxy': ['proxy', 'rpm_snapshots'],
  'terraform:proxy': ['proxy', 'signed_urls'],
  'conan:proxy': ['proxy'],
  'galaxy:proxy': ['proxy'],
  'hf:hosted': ['signed_urls'],
  'hf:proxy': ['proxy'],
  'apm:proxy': ['proxy'],
};

const SIGNED_URLS_REASON =
  'no signing key is configured in [signing]; the URLs that carry no credential require signing keys';

const CONFORMANCE: Record<string, ModeCapability['conformance']> = {
  'maven2:hosted': {
    deployment_commit: 'abc1234',
    verified: true,
    status: 'verified',
    cases: [
      {
        suite: 'hsp109_maven_cli',
        case: 'mvn_deploys_and_resolves_a_release_and_a_snapshot',
        client: 'mvn',
        modality: 'hosted',
        status: 'verified',
        client_version: 'maven 3.9.9',
        route: '/repository/mvn-release/com/hodei/uat/lib',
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
        suite: 'hsp111_npm_e2e',
        case: 'proxies_and_groups_do_not_accept_publications',
        client: 'http',
        modality: 'proxy',
        status: 'unverified',
        reason: 'the case was never run on this deployment',
      },
    ],
  },
};

/**
 * Every cell the fixture declares, derived from the two lists the
 * release maintains: the formats it declares and the cells it refuses.
 *
 * The counts of the test are computed out of this list and never
 * written by hand, so a number cannot drift away from the truth the
 * fixture holds: a format the API declares, or a cell the API starts
 * to serve, moves the counts on its own.
 */
const FIXTURE_CELLS = DECLARED_FORMATS.flatMap(format =>
  MODES.map(mode => {
    const key = `${format}:${mode}`;
    return {
      key,
      format,
      mode,
      refused: key in UNSUPPORTED_NOTES,
    };
  })
);

/** How many cells the fixture declares in total. */
const TOTAL_CELLS = FIXTURE_CELLS.length;

/** One cell of the fixture, as the view derives it. */
type FixtureCell = (typeof FIXTURE_CELLS)[number];

/**
 * The operational state of a cell of the fixture, as the view derives
 * it: served, degraded by a missing dependency, or refused by the
 * release.
 */
const stateOf = (
  cell: FixtureCell,
  degradedReasons: Record<string, string>
): 'served' | 'degraded' | 'unsupported' =>
  cell.refused
    ? 'unsupported'
    : cell.key in degradedReasons
      ? 'degraded'
      : 'served';

/** How many cells of the fixture sit in each state. */
const countCells = (
  degradedReasons: Record<string, string> = {}
): { served: number; degraded: number; unsupported: number } => {
  const counts = { served: 0, degraded: 0, unsupported: 0 };
  for (const cell of FIXTURE_CELLS) {
    counts[stateOf(cell, degradedReasons)] += 1;
  }
  return counts;
};

/** The summary the view prints, with its counts derived from the fixture. */
const summaryText = (degradedReasons: Record<string, string> = {}): string => {
  const counts = countCells(degradedReasons);
  return `${TOTAL_CELLS} cells: ${counts.served} served · ${counts.degraded} unavailable · ${counts.unsupported} not supported`;
};

/**
 * How many cells the view shows with the given filters, counted the
 * way the view counts them: over the cells of the fixture, not over a
 * number written down somewhere else.
 */
const visibleCellCount = (
  filters: { format?: string; mode?: string; state?: string },
  degradedReasons: Record<string, string> = {}
): number =>
  FIXTURE_CELLS.filter(
    cell =>
      (filters.format === undefined || cell.format === filters.format) &&
      (filters.mode === undefined || cell.mode === filters.mode) &&
      (filters.state === undefined ||
        stateOf(cell, degradedReasons) === filters.state)
  ).length;

/** The sentence the view prints with the count of the visible cells. */
const showingText = (visible: number, total: number = TOTAL_CELLS): string =>
  `Showing ${visible} of ${total} cells`;

/**
 * The operations of a format the API newly declares: the hosted one is
 * served and the other two are refused.
 */
const SWIFT_OPERATIONS: ModeCapability[] = [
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
];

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
    : (CELL_DIALECTS[key] ?? 'unsupported');
  return {
    mode,
    dialect,
    declarable: !unsupported,
    served: !unsupported && degradedReason === undefined,
    accreditation,
    accredited_with_native_client: accreditation === 'native_client',
    requires: CELL_REQUIRES[key] ?? [],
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
): CanonicalCapabilitiesResponse => {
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
    profiles: [
      {
        name: 'mcp-descriptor-registry',
        kind: 'descriptor_registry',
        dialect: 'mcp-registry-v0.1',
        served: true,
        accreditation: 'protocol_only',
        accredited_with_native_client: false,
        requires: ['catalog_writer', 'catalog_reader', 'content_store'],
        note: 'the descriptors are published administratively under Cedar; the packages they point at are verified by digest, and the servers are never run; the group of the catalogs is a read-only view of this same dialect over the private registry and the mirror, and is not a repository format',
      },
    ],
    deployment: {
      repository_creation: { available: true },
      catalog_search: { available: true },
      trusted_channel: { available: true },
      promotions: { available: true },
      trusted_publishers: { available: true },
      investigations: { available: true },
      mcp_registry: { available: true },
      mcp_mirror: { available: true },
      repository_configuration: { available: true },
      mcp_mirror_review: { available: true },
      iam_admin: { available: false },
      proxy: { available: true },
      apt_snapshots: { available: true },
      rpm_snapshots: { available: true },
      signed_urls: {
        available:
          !('terraform:proxy' in degradedReasons) &&
          !('hf:hosted' in degradedReasons),
        reason:
          degradedReasons['terraform:proxy'] ?? degradedReasons['hf:hosted'],
      },
    },
    // The matrix projection reads formats and profiles; the fixture carries
    // no operation actions because none of these tests consult them.
    actions: [],
    public_base_url: 'https://artifacts.example.com',
  };
};

// The explorer now also renders the coverage map, whose rows link to
// real screens; like the application, the test renders it in a router.
const renderExplorer = () =>
  render(
    <MemoryRouter>
      <CapabilityExplorer />
    </MemoryRouter>
  );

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
    expectTypeOf<
      Awaited<ReturnType<typeof capabilities>>
    >().toEqualTypeOf<CanonicalCapabilitiesResponse>();
    expectTypeOf<Capabilities>().toEqualTypeOf<CanonicalCapabilitiesResponse>();

    renderExplorer();

    expect(await screen.findByRole('table')).toBeInTheDocument();
    expect(screen.getByTestId('capability-summary')).toHaveTextContent(
      summaryText()
    );
    expect(screen.getByText(showingText(TOTAL_CELLS))).toBeInTheDocument();
    // One header row plus every declared cell.
    const rows = within(screen.getByRole('table')).getAllByRole('row');
    expect(rows).toHaveLength(TOTAL_CELLS + 1);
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
    expect(
      within(helmGroup).getByText('helm-classic-index')
    ).toBeInTheDocument();
  });

  it('serves the apm proxy and the apm group', async () => {
    renderExplorer();

    // The apm proxy is served: the release resolves the versions document
    // and the package archive against the upstream registry.
    const apmProxy = await screen.findByTestId('capability-cell-apm-proxy');
    expect(within(apmProxy).getByText('Served')).toBeInTheDocument();
    expect(within(apmProxy).getByText('apm-registry')).toBeInTheDocument();

    // The apm group is served too: the group composes the versions its
    // members declare, and every version is owned by the first member of
    // the configured precedence.
    const apmGroup = screen.getByTestId('capability-cell-apm-group');
    expect(within(apmGroup).getByText('Served')).toBeInTheDocument();
    expect(within(apmGroup).getByText('apm-registry')).toBeInTheDocument();
    expect(
      within(apmGroup).queryByText('Not supported')
    ).not.toBeInTheDocument();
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

  it('serves the hosted hf, where the client publishes the model', async () => {
    renderExplorer();

    const hfHosted = await screen.findByTestId('capability-cell-hf-hosted');
    expect(within(hfHosted).getByText('Served')).toBeInTheDocument();
    expect(within(hfHosted).getByText('hf-hub-hosted')).toBeInTheDocument();
    expect(
      within(hfHosted).getByText('Native client accredited')
    ).toBeInTheDocument();
  });

  it('names the reason of an unsupported format and ties it to its badge', async () => {
    renderExplorer();

    const hfGroup = await screen.findByTestId('capability-cell-hf-group');
    // The refusal is said twice in the row, as the operational state and
    // as the declared accreditation; only the state badge carries the
    // reason.
    const notSupportedBadges = within(hfGroup).getAllByText('Not supported');
    expect(notSupportedBadges).toHaveLength(2);
    const badge = notSupportedBadges.find(
      candidate => candidate.getAttribute('aria-describedby') !== null
    );
    expect(badge).toBeDefined();
    const reasonId = badge?.getAttribute('aria-describedby');
    expect(reasonId).toBeTruthy();
    expect(document.getElementById(reasonId ?? '')?.textContent).toContain(
      'hf has no group modality'
    );
    // A refused cell offers nothing the API would refuse back.
    expect(within(hfGroup).queryByRole('button')).not.toBeInTheDocument();
  });

  it('renders nullable details and unknown accreditation without claiming verification', async () => {
    const nullableOperation: ModeCapability = {
      mode: 'hosted',
      dialect: 'future-http',
      declarable: false,
      served: false,
      accreditation: 'not_supported',
      accredited_with_native_client: false,
      requires: [],
      note: null,
      unavailable_reason: null,
      conformance: null,
    };
    const payload = capabilitiesPayload({}, [
      {
        name: 'future',
        operations: [
          nullableOperation,
          {
            ...nullableOperation,
            mode: 'proxy',
            declarable: true,
            accreditation: 'protocol_only',
            conformance: {
              deployment_commit: null,
              verified: false,
              status: 'unverified',
              reason: null,
              cases: [
                {
                  suite: 'declared-suite',
                  case: 'declared-only',
                  client: 'http',
                  modality: 'proxy',
                  status: 'unverified',
                  reason: null,
                  client_version: null,
                  route: null,
                },
              ],
            },
          },
          {
            ...nullableOperation,
            mode: 'group',
            declarable: true,
            served: true,
            accreditation: 'future_accreditation',
            accredited_with_native_client: true,
          },
        ],
      },
    ]);
    server.use(
      http.get('/api/v1/capabilities', () => HttpResponse.json(payload))
    );
    renderExplorer();

    const unsupported = await screen.findByTestId(
      'capability-cell-future-hosted'
    );
    expect(
      within(unsupported).getByText(
        'this release does not declare this format and modality'
      )
    ).toBeInTheDocument();
    expect(within(unsupported).queryByRole('button')).not.toBeInTheDocument();

    const degraded = rowOf('future', 'proxy');
    expect(
      within(degraded).getByText(
        'the deployment does not state why this operation is unavailable'
      )
    ).toBeInTheDocument();
    expect(within(degraded).getByText('Unverified')).toBeInTheDocument();
    expect(
      within(degraded).queryByText('Verified (observed)')
    ).not.toBeInTheDocument();

    const unknown = rowOf('future', 'group');
    expect(within(unknown).getByText('Not reported')).toBeInTheDocument();
    expect(
      within(unknown).queryByText('Native client accredited')
    ).not.toBeInTheDocument();
    expect(
      within(unknown).getByText('No observation reported')
    ).toBeInTheDocument();
    expect(
      within(unknown).queryByText('Verified (observed)')
    ).not.toBeInTheDocument();
  });

  it('shows a degraded cell with its missing dependency and no creation offer', async () => {
    // The signing keys are what the mirror of terraform and the hosted hf
    // need: without them, both are unavailable.
    const degradedReasons = {
      'terraform:proxy': SIGNED_URLS_REASON,
      'hf:hosted': SIGNED_URLS_REASON,
    };
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(capabilitiesPayload(degradedReasons))
      )
    );
    renderExplorer();

    expect(await screen.findByTestId('capability-summary')).toHaveTextContent(
      summaryText(degradedReasons)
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
    const degradedReasons = { 'terraform:proxy': SIGNED_URLS_REASON };
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(capabilitiesPayload(degradedReasons))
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
    expect(
      screen.getByText(
        showingText(visibleCellCount({ format: 'rpm' }, degradedReasons))
      )
    ).toBeInTheDocument();
    expect(rowOf('rpm', 'hosted')).toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-cell-raw-hosted')
    ).not.toBeInTheDocument();

    await user.selectOptions(formatFilter, 'all');
    await user.selectOptions(modeFilter, 'proxy');
    expect(
      screen.getByText(
        showingText(visibleCellCount({ mode: 'proxy' }, degradedReasons))
      )
    ).toBeInTheDocument();

    await user.selectOptions(statusFilter, 'degraded');
    expect(
      screen.getByText(
        showingText(visibleCellCount({ state: 'degraded' }, degradedReasons))
      )
    ).toBeInTheDocument();
    expect(
      screen.getByTestId('capability-cell-terraform-proxy')
    ).toBeInTheDocument();

    // Filters combine: the only degraded terraform cell is the proxy one.
    await user.selectOptions(formatFilter, 'terraform');
    expect(
      screen.getByText(
        showingText(
          visibleCellCount(
            { format: 'terraform', state: 'degraded' },
            degradedReasons
          )
        )
      )
    ).toBeInTheDocument();

    await user.selectOptions(modeFilter, 'all');
    await user.selectOptions(statusFilter, 'all');
    // With the modality filter lifted, terraform owns three cells:
    // hosted served, proxy degraded, group refused.
    expect(
      screen.getByText(
        showingText(visibleCellCount({ format: 'terraform' }, degradedReasons))
      )
    ).toBeInTheDocument();
    expect(rowOf('terraform', 'hosted')).toBeInTheDocument();
    expect(rowOf('terraform', 'proxy')).toBeInTheDocument();
    expect(rowOf('terraform', 'group')).toBeInTheDocument();

    await user.selectOptions(formatFilter, 'hf');
    await user.selectOptions(statusFilter, 'served');
    expect(
      screen.getByText(
        showingText(
          visibleCellCount({ format: 'hf', state: 'served' }, degradedReasons)
        )
      )
    ).toBeInTheDocument();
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
    expect(
      screen.getByText(showingText(visibleCellCount({ state: 'unsupported' })))
    ).toBeInTheDocument();
    expect(rowOf('hf', 'group')).toBeInTheDocument();
    expect(rowOf('terraform', 'group')).toBeInTheDocument();
    // The hosted hf is served: the client publishes the model there.
    expect(
      screen.queryByTestId('capability-cell-hf-hosted')
    ).not.toBeInTheDocument();
    // The galaxy group and the apm group are served now, so they are not
    // refused cells.
    expect(
      screen.queryByTestId('capability-cell-galaxy-group')
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId('capability-cell-apm-group')
    ).not.toBeInTheDocument();
    // The apm proxy is served, so it is not a refused cell.
    expect(
      screen.queryByTestId('capability-cell-apm-proxy')
    ).not.toBeInTheDocument();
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

  it('explains the absent client example in the cell, before any click', async () => {
    renderExplorer();

    const terraformHosted = await screen.findByTestId(
      'capability-cell-terraform-hosted'
    );
    // No enabled action leads to a missing-recipe failure: the absence
    // is said in the cell itself, and creation stays offered.
    expect(
      within(terraformHosted).queryByRole('button', {
        name: 'Show a client connection example for terraform hosted',
      })
    ).not.toBeInTheDocument();
    expect(
      within(terraformHosted).getByText(
        'No client connection example for this format'
      )
    ).toBeInTheDocument();
    expect(
      within(terraformHosted).getByRole('button', {
        name: 'Create a hosted terraform repository',
      })
    ).toBeInTheDocument();
  });

  it('says the absence in the cell when the served Helm dialect is not known here', async () => {
    const payload = capabilitiesPayload();
    for (const format of [...payload.declared_formats, ...payload.formats]) {
      if (format.name !== 'helm') {
        continue;
      }
      for (const operation of format.operations) {
        operation.dialect = 'helm-future-x';
      }
    }
    server.use(
      http.get('/api/v1/capabilities', () => HttpResponse.json(payload))
    );
    renderExplorer();

    const helmHosted = await screen.findByTestId('capability-cell-helm-hosted');
    expect(within(helmHosted).getByText('Served')).toBeInTheDocument();
    expect(
      within(helmHosted).queryByRole('button', {
        name: 'Show a client connection example for helm hosted',
      })
    ).not.toBeInTheDocument();
    expect(
      within(helmHosted).getByText(
        'No client connection example for this format'
      )
    ).toBeInTheDocument();
  });

  it('walks every served cell: recipe of its protocol or absence said beforehand, and VERIFIED only for its own observed cell', async () => {
    const user = userEvent.setup();
    renderExplorer();
    await screen.findByRole('table');

    // The prior recipe modalities are conserved and counted here: the
    // walk derives the served cells from the fixture the API answer is
    // built from, so a cell the API adds is walked without an edit.
    const RECIPE_FORMATS = new Set([
      'raw',
      'oci',
      'maven2',
      'npm',
      'pypi',
      'cargo',
      'nuget',
      'go',
      'apt',
      'rpm',
      'helm',
    ]);
    const servedCells = FIXTURE_CELLS.filter(
      cell => stateOf(cell, {}) === 'served'
    );
    const withRecipe = servedCells.filter(cell =>
      RECIPE_FORMATS.has(cell.format)
    );
    // The single explicit pin: the acceptance criterion requires
    // conserving the 33 prior recipe modalities. It is a requirement
    // written here on purpose, not a count derived from the fixture.
    expect(withRecipe).toHaveLength(33);

    const failures: string[] = [];
    for (const cell of servedCells) {
      const row = rowOf(cell.format, cell.mode);
      const connect = within(row).queryByRole('button', {
        name: `Show a client connection example for ${cell.format} ${cell.mode}`,
      });
      if (!RECIPE_FORMATS.has(cell.format)) {
        if (connect !== null) {
          failures.push(`${cell.key}: enabled example without a recipe`);
        }
        if (
          within(row).queryByText(
            'No client connection example for this format'
          ) === null
        ) {
          failures.push(`${cell.key}: absence not explained in the cell`);
        }
        continue;
      }
      if (connect === null) {
        failures.push(`${cell.key}: prior recipe modality lost its example`);
        continue;
      }
      await user.click(connect);
      const dialog = await screen.findByRole('dialog');
      const text = dialog.textContent ?? '';
      const dialect = CELL_DIALECTS[cell.key];
      if (cell.format === 'helm') {
        if (!text.includes('/helm/my-repository')) {
          failures.push(
            `${cell.key}: classic helm does not use the /helm/ index`
          );
        }
        if (text.includes('/v2/')) {
          failures.push(
            `${cell.key}: classic helm copy carries the OCI surface`
          );
        }
      }
      if (cell.format === 'oci' && !text.includes('/v2/my-repository')) {
        failures.push(`${cell.key}: oci does not keep /v2/`);
      }
      if (text.includes('No native client instructions are available')) {
        failures.push(`${cell.key}: enabled action found no recipe`);
      }
      const verifiedBadge = within(dialog).queryByText('VERIFIED');
      const observedVerified = CONFORMANCE[cell.key]?.verified === true;
      if (observedVerified && verifiedBadge === null) {
        failures.push(
          `${cell.key}: observed cell is not accredited in its dialog`
        );
      }
      if (!observedVerified && verifiedBadge !== null) {
        failures.push(
          `${cell.key}: VERIFIED shown without compatible observed evidence`
        );
      }
      if (dialect !== undefined && !text.includes(dialect)) {
        failures.push(
          `${cell.key}: dialog does not name its dialect ${dialect}`
        );
      }
      await user.click(
        within(dialog).getAllByRole('button', { name: 'Close' })[0]
      );
      await waitFor(() =>
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
      );
    }
    expect(failures).toEqual([]);
  });

  it('adds a row and a filter option for a format the API newly declares', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json(
          capabilitiesPayload({}, [
            {
              name: 'swift',
              operations: SWIFT_OPERATIONS,
            },
          ])
        )
      )
    );
    const user = userEvent.setup();
    renderExplorer();

    // The new format brings its own cells, and the totals follow it.
    const total = TOTAL_CELLS + SWIFT_OPERATIONS.length;
    expect(
      await screen.findByText(showingText(total, total))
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
    expect(
      screen.getByText(showingText(SWIFT_OPERATIONS.length, total))
    ).toBeInTheDocument();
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

  it('shows the console coverage map below the matrix, and also when the matrix cannot load', async () => {
    // The map links the administration area only for an admitted
    // principal; this explorer renders under an admitted session.
    useAuthStore.setState({ administrativeCapability: 'granted' });
    renderExplorer();

    expect(
      await screen.findByRole('heading', { name: 'Console coverage map' })
    ).toBeInTheDocument();
    expect(screen.getByTestId('coverage-summary')).toBeInTheDocument();
    expect(screen.getByTestId('coverage-audit')).toHaveTextContent(
      'In the console'
    );
    expect(
      within(screen.getByTestId('coverage-audit')).getByRole('link', {
        name: 'Open Activity',
      })
    ).toHaveAttribute('href', '/console/activity');
    expect(
      screen.getByRole('link', { name: 'Open Administration' })
    ).toHaveAttribute('href', '/admin');
  });

  it('still declares the coverage when the capabilities cannot be loaded', async () => {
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

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expect(screen.getByTestId('coverage-summary')).toBeInTheDocument();
  });
});
