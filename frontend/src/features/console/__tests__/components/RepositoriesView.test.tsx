import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import type { RepositoryList, RepositorySummary } from '../../api/types';
import { RepositoriesView } from '../../components/RepositoriesView';

const renderRepositoriesView = () =>
  render(
    <MemoryRouter>
      <RepositoriesView />
    </MemoryRouter>
  );

const CONNECT_REPOSITORIES: RepositorySummary[] = [
  { name: 'doc-maven', format: 'maven2', mode: 'hosted', channel: 'open' },
  { name: 'npmjs-proxy', format: 'npm', mode: 'proxy', channel: 'trusted' },
  { name: 'doc-oci', format: 'oci', mode: 'hosted', channel: 'open' },
];

describe('RepositoriesView', () => {
  afterEach(() => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: undefined,
    });
    vi.restoreAllMocks();
  });

  it('copies a support summary naming the repositories load', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn(async () => undefined);
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json(
          {
            error: 'unavailable',
            message: 'cannot answer',
            correlation_id: 'req-repos-1',
          },
          { status: 503 }
        )
      )
    );
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: /Copy support summary/ })
    );

    expect(writeText).toHaveBeenCalledWith(
      [
        'Hodei console failure',
        'Operation: Loading repositories',
        'Status: 503',
        'Reference: req-repos-1',
      ].join('\n')
    );
  });

  beforeEach(() => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json<RepositoryList>({
          repositories: CONNECT_REPOSITORIES,
        })
      ),
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [
            { name: 'maven2', modes: ['hosted', 'proxy', 'group'] },
            { name: 'npm', modes: ['hosted', 'proxy', 'group'] },
            { name: 'oci', modes: ['hosted', 'group'] },
          ],
          public_base_url: 'https://artifacts.example.com',
        })
      )
    );
  });

  it('refreshes the repository list after creating a repository from capabilities', async () => {
    const user = userEvent.setup();
    const repositories: RepositorySummary[] = [
      {
        name: 'releases',
        format: 'maven2',
        mode: 'hosted',
        channel: 'open',
      },
    ];

    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({ repositories })
      ),
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [{ name: 'terraform', modes: ['hosted'] }],
        })
      ),
      http.post('/api/v1/catalog/repositories', async ({ request }) => {
        const body = (await request.json()) as {
          name: string;
          format: string;
          mode: string;
        };
        const created = {
          name: body.name,
          format: body.format,
          mode: body.mode,
          channel: 'open',
        };
        repositories.push(created);
        return HttpResponse.json(created, { status: 201 });
      })
    );

    renderRepositoriesView();

    expect(await screen.findByText('releases')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /New repository/ }));
    expect(
      await screen.findByRole('option', { name: 'terraform' })
    ).toBeInTheDocument();

    await user.type(screen.getByLabelText('Name'), 'infra');
    await user.selectOptions(screen.getByRole('combobox'), 'terraform');
    await user.click(screen.getByRole('radio', { name: /Hosted/ }));
    await user.click(screen.getByRole('button', { name: 'Create' }));

    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
    expect(await screen.findByText('infra')).toBeInTheDocument();
  });

  it('keeps the dialog open with an error and does not refresh on 403 or 409', async () => {
    const user = userEvent.setup();
    let listCalls = 0;

    server.use(
      http.get('/api/v1/catalog/repositories', () => {
        listCalls += 1;
        return HttpResponse.json({ repositories: [] });
      }),
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [{ name: 'oci', modes: ['hosted'] }],
        })
      ),
      http.post('/api/v1/catalog/repositories', () =>
        HttpResponse.json(
          { error: 'permission', message: 'forbidden' },
          { status: 403 }
        )
      )
    );

    renderRepositoriesView();

    await screen.findByText('There is no repository you may read');
    expect(listCalls).toBe(1);

    await user.click(screen.getByRole('button', { name: /New repository/ }));
    await user.type(await screen.findByLabelText('Name'), 'denied-repo');
    await user.selectOptions(screen.getByRole('combobox'), 'oci');
    await user.click(screen.getByRole('radio', { name: /Hosted/ }));
    await user.click(screen.getByRole('button', { name: 'Create' }));

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(listCalls).toBe(1);
  });

  it('preserves unknown wire literals without trusted badges or client recipes', async () => {
    const payload: RepositoryList = {
      repositories: [
        {
          name: 'future-wire',
          format: 'npm',
          mode: 'federated',
          channel: 'future-channel',
        },
        {
          name: 'prototype-wire',
          format: 'npm',
          mode: '__proto__',
          channel: 'constructor',
        },
        {
          name: 'constructor-wire',
          format: 'npm',
          mode: 'constructor',
          channel: '__proto__',
        },
        {
          name: 'trusted-wire',
          format: 'npm',
          mode: 'hosted',
          channel: 'trusted',
        },
      ],
    };
    server.use(
      http.get('/api/v1/catalog/repositories', () => HttpResponse.json(payload))
    );
    renderRepositoriesView();

    await screen.findByText('future-wire');
    const cards = screen.getAllByRole('listitem');
    expect(cards).toHaveLength(4);
    expect(within(cards[0]).getByText('federated')).toBeInTheDocument();
    expect(within(cards[0]).getByText('future-channel')).toHaveClass(
      'bg-[var(--hodei-border)]'
    );
    expect(within(cards[0]).queryByText('Trusted')).not.toBeInTheDocument();
    expect(within(cards[1]).getByText('__proto__')).toBeInTheDocument();
    expect(within(cards[1]).getByText('constructor')).toHaveClass(
      'bg-[var(--hodei-border)]'
    );
    expect(within(cards[2]).getByText('constructor')).toBeInTheDocument();
    expect(within(cards[2]).getByText('__proto__')).toHaveClass(
      'bg-[var(--hodei-border)]'
    );
    expect(within(cards[3]).getByText('Hosted')).toBeInTheDocument();
    expect(within(cards[3]).getByText('Trusted')).toHaveClass('bg-green-100');

    // Modalities outside the recipe vocabulary get no enabled action
    // that fails afterwards: the absence is said on the card itself.
    for (const card of cards.slice(0, 3)) {
      expect(
        within(card).queryByRole('button', { name: /^Connect client to / })
      ).not.toBeInTheDocument();
      expect(
        within(card).getByText('No client connection example for this format')
      ).toBeInTheDocument();
    }
    expect(
      within(cards[3]).getByRole('button', {
        name: 'Connect client to trusted-wire',
      })
    ).toBeInTheDocument();
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('shows a Maven recipe using the configured public base URL, accredited only by its own observed evidence', async () => {
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: 'Connect client to doc-maven' })
    );

    const dialog = await screen.findByRole('dialog');
    // The capabilities fixture carries no conformance report for this
    // cell: the recipe is a guide and claims no verification here.
    expect(within(dialog).queryByText('VERIFIED')).not.toBeInTheDocument();
    expect(within(dialog).getByText('NOT_RUN')).toBeInTheDocument();
    expect(
      within(dialog).getByText(/not been verified on this deployment/)
    ).toBeInTheDocument();
    expect(within(dialog).getByText(/Apache Maven 3\.9\+/)).toBeInTheDocument();
    expect(
      within(dialog).getByText(
        'https://artifacts.example.com/repository/doc-maven'
      )
    ).toBeInTheDocument();
    expect(within(dialog).getByText(/mvn deploy/)).toBeInTheDocument();
    expect(
      within(dialog).getByText(/<value>Bearer \$\{env\.HODEI_TOKEN\}<\/value>/)
    ).toBeInTheDocument();
  });

  it('shows a read-only npm proxy recipe without a publish command', async () => {
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', {
        name: 'Connect client to npmjs-proxy',
      })
    );

    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).queryByText('VERIFIED')).not.toBeInTheDocument();
    expect(within(dialog).getByText('NOT_RUN')).toBeInTheDocument();
    expect(within(dialog).getByText(/npm 10\+/)).toBeInTheDocument();
    expect(within(dialog).getByText(/npm install/)).toBeInTheDocument();
    expect(within(dialog).queryByText(/npm publish/)).not.toBeInTheDocument();
  });

  it('accredits VERIFIED on a real repository only when its own cell was observed verified', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          declared_formats: [
            {
              name: 'maven2',
              modes: ['hosted'],
              operations: [
                {
                  mode: 'hosted',
                  dialect: 'maven2-http',
                  declarable: true,
                  served: true,
                  accreditation: 'native_client',
                  accredited_with_native_client: true,
                  requires: [],
                  conformance: {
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
                      },
                    ],
                  },
                },
              ],
            },
          ],
          public_base_url: 'https://artifacts.example.com',
        })
      )
    );
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: 'Connect client to doc-maven' })
    );

    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText('VERIFIED')).toBeInTheDocument();
    expect(within(dialog).getByText(/maven2-http/)).toBeInTheDocument();
    expect(
      within(dialog).queryByText(/not been verified on this deployment/)
    ).not.toBeInTheDocument();
  });

  it('explains the absence instead of guessing when two cells match the repository', async () => {
    const mavenOperation = {
      mode: 'hosted',
      dialect: 'maven2-http',
      declarable: true,
      served: true,
      accreditation: 'native_client',
      accredited_with_native_client: true,
      requires: [],
    };
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          // The same (format, mode) twice: deriving either cell could
          // accredit this repository with the other's evidence.
          declared_formats: [
            {
              name: 'maven2',
              modes: ['hosted'],
              operations: [
                {
                  ...mavenOperation,
                  conformance: {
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
                      },
                    ],
                  },
                },
              ],
            },
            {
              name: 'maven2',
              modes: ['hosted'],
              operations: [mavenOperation],
            },
          ],
          public_base_url: 'https://artifacts.example.com',
        })
      )
    );
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: 'Connect client to doc-maven' })
    );

    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(
        'No native client instructions are available for this repository format.'
      )
    ).toBeInTheDocument();
    expect(within(dialog).queryByText('VERIFIED')).not.toBeInTheDocument();
    expect(within(dialog).queryByText(/mvn deploy/)).not.toBeInTheDocument();
    expect(dialog.querySelector('pre')).toBeNull();
  });

  it('says the absence on the card of a repository whose format has no recipe', async () => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({
          repositories: [
            {
              name: 'infra-modules',
              format: 'terraform',
              mode: 'hosted',
              channel: 'open',
            },
          ],
        })
      )
    );
    renderRepositoriesView();

    const card = await screen.findByText('infra-modules');
    const item = card.closest('li');
    expect(item).not.toBeNull();
    expect(
      within(item as HTMLElement).queryByRole('button', {
        name: 'Connect client to infra-modules',
      })
    ).not.toBeInTheDocument();
    expect(
      within(item as HTMLElement).getByText(
        'No client connection example for this format'
      )
    ).toBeInTheDocument();
  });

  it('fabricates no classic Helm recipe when the derived cell dialect is unknown', async () => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({
          repositories: [
            {
              name: 'charts',
              format: 'helm',
              mode: 'hosted',
              channel: 'open',
            },
          ],
        })
      ),
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          declared_formats: [
            {
              name: 'helm',
              modes: ['hosted'],
              operations: [
                {
                  mode: 'hosted',
                  dialect: 'helm-future-x',
                  declarable: true,
                  served: true,
                  accreditation: 'native_client',
                  accredited_with_native_client: true,
                  requires: [],
                },
              ],
            },
          ],
          public_base_url: 'https://artifacts.example.com',
        })
      )
    );
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: 'Connect client to charts' })
    );

    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(
        'No native client instructions are available for this repository format.'
      )
    ).toBeInTheDocument();
    const text = dialog.textContent ?? '';
    expect(text).not.toContain('helm repo add');
    expect(text).not.toContain('/helm/charts');
    expect(within(dialog).queryByText('VERIFIED')).not.toBeInTheDocument();
  });

  it('marks OCI as not run and falls back to the validated browser origin', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [{ name: 'oci', modes: ['hosted', 'group'] }],
        })
      )
    );
    const user = userEvent.setup();
    renderRepositoriesView();

    await user.click(
      await screen.findByRole('button', { name: 'Connect client to doc-oci' })
    );

    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText('NOT_RUN')).toBeInTheDocument();
    expect(within(dialog).getByText(/Origin \(browser\):/)).toBeInTheDocument();
    expect(
      within(dialog).getByText('docker login localhost:3000')
    ).toBeInTheDocument();
  });

  it('keeps only the selected repository section in the tab sequence', async () => {
    const user = userEvent.setup();
    renderRepositoriesView();
    await screen.findByText('doc-maven');

    const tablist = screen.getByRole('tablist', {
      name: 'Repository console sections',
    });
    const repositories = within(tablist).getByRole('tab', {
      name: 'Repositories',
    });
    const capabilities = within(tablist).getByRole('tab', {
      name: 'Capability explorer',
    });

    expect(repositories).toHaveAttribute('tabindex', '0');
    expect(capabilities).toHaveAttribute('tabindex', '-1');
    await user.tab();
    expect(repositories).toHaveFocus();
    await user.tab();
    expect(
      screen.getByRole('button', { name: /New repository/ })
    ).toHaveFocus();
    await user.tab({ shift: true });
    expect(repositories).toHaveFocus();
  });

  it.each([
    ['Repositories', '{ArrowRight}', 'Capability explorer'],
    ['Capability explorer', '{ArrowRight}', 'Repositories'],
    ['Repositories', '{ArrowLeft}', 'Capability explorer'],
    ['Capability explorer', '{ArrowLeft}', 'Repositories'],
    ['Repositories', '{Home}', 'Repositories'],
    ['Capability explorer', '{Home}', 'Repositories'],
    ['Repositories', '{End}', 'Capability explorer'],
    ['Capability explorer', '{End}', 'Capability explorer'],
  ])(
    'moves from %s with %s to %s without a pointer',
    async (initial, key, expected) => {
      const user = userEvent.setup();
      renderRepositoriesView();
      await screen.findByText('doc-maven');

      const tablist = screen.getByRole('tablist', {
        name: 'Repository console sections',
      });
      await user.tab();
      if (initial === 'Capability explorer') {
        await user.keyboard('{End}');
      }
      expect(within(tablist).getByRole('tab', { name: initial })).toHaveFocus();

      await user.keyboard(key);

      const selected = within(tablist).getByRole('tab', {
        name: expected,
        selected: true,
      });
      expect(selected).toHaveFocus();
      expect(selected).toHaveAttribute('tabindex', '0');
      const inactive = within(tablist).getByRole('tab', { selected: false });
      expect(inactive).toHaveAttribute('tabindex', '-1');
      const panel = screen.getByRole('tabpanel', { name: expected });
      expect(screen.getAllByRole('tabpanel')).toHaveLength(1);
      expect(selected).toHaveAttribute('aria-controls', panel.id);
      expect(panel).toHaveAttribute('aria-labelledby', selected.id);
      expect(
        document.getElementById(inactive.getAttribute('aria-controls')!)
      ).toBeNull();
      if (expected === 'Repositories') {
        expect(await within(panel).findByText('doc-maven')).toBeInTheDocument();
        expect(
          within(panel).getByRole('button', { name: /New repository/ })
        ).toBeEnabled();
      } else {
        expect(
          await within(panel).findByRole('heading', { name: expected })
        ).toBeInTheDocument();
        expect(
          within(panel).getByText('Showing 8 of 8 cells')
        ).toBeInTheDocument();
      }
    }
  );

  it('opens the capability explorer from its tab and returns to the repositories', async () => {
    const user = userEvent.setup();
    renderRepositoriesView();

    expect(await screen.findByText('doc-maven')).toBeInTheDocument();
    expect(
      screen.getByRole('tab', { name: 'Repositories', selected: true })
    ).toBeInTheDocument();

    await user.click(screen.getByRole('tab', { name: 'Capability explorer' }));

    // The capabilities mock of this suite declares three formats without
    // operations: the matrix derives 8 cells (3 + 3 + 2) from it.
    expect(
      await screen.findByRole('heading', { name: 'Capability explorer' })
    ).toBeInTheDocument();
    expect(screen.getByText('Showing 8 of 8 cells')).toBeInTheDocument();
    expect(screen.getByTestId('capability-summary')).toHaveTextContent(
      '8 cells: 8 served · 0 unavailable · 0 not supported'
    );
    expect(
      screen.getByRole('tab', { name: 'Capability explorer', selected: true })
    ).toBeInTheDocument();

    await user.click(screen.getByRole('tab', { name: 'Repositories' }));
    expect(await screen.findByText('doc-maven')).toBeInTheDocument();
  });

  it('announces the browse destination in each repository link name without changing its visible text or target (HSP-549)', async () => {
    renderRepositoriesView();

    for (const repository of CONNECT_REPOSITORIES) {
      const link = await screen.findByRole('link', {
        name: `Browse artifacts in ${repository.name}`,
      });
      // The visible text stays the bare repository name...
      expect(link.textContent?.trim()).toBe(repository.name);
      // ...and the destination stays the scoped browser.
      expect(link).toHaveAttribute(
        'href',
        `/console/browse?repository=${encodeURIComponent(repository.name)}`
      );
    }
    // The bare name alone no longer poses as the destination.
    expect(
      screen.queryByRole('link', { name: 'doc-maven' })
    ).not.toBeInTheDocument();
  });
});
