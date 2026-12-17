/**
 * The management of a repository from its own card (HSP-525).
 *
 * The card is the single door of the repository: the current
 * configuration is read before it is edited, the editable fields are
 * the ones the PATCH contract accepts (tags, admission, freeze), every
 * other served setting is shown read-only with its reason, and a save
 * is only claimed after the re-read confirms it. A refusal (403) shows
 * its motive and stops offering the refused action.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, describe, expect, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import type { RepositorySummary } from '../../api/types';
import { RepositoriesView } from '../../components/RepositoriesView';

const RELEASES: RepositorySummary = {
  name: 'releases',
  format: 'raw',
  mode: 'hosted',
  channel: 'open',
};

const NPM_PROXY: RepositorySummary = {
  name: 'npmjs-proxy',
  format: 'npm',
  mode: 'proxy',
  channel: 'trusted',
};

/** A served configuration the fake server keeps and mutates. */
interface StoredConfiguration {
  repository: string;
  version: number;
  updated_at: string;
  settings: Record<string, unknown>;
}

const storedConfiguration = (
  overrides: Partial<StoredConfiguration> = {}
): StoredConfiguration => ({
  repository: 'releases',
  version: 3,
  updated_at: '2026-12-17T10:00:00Z',
  settings: {
    tags: ['stable'],
    admission: { required: ['integrity'], policy_version: '1' },
    proxy: {
      upstream: {
        id: 'releases',
        url: 'https://upstream.example.org/',
        password: '[REDACTED]',
      },
    },
    trust: { serve: 'trusted' },
  },
  ...overrides,
});

const renderRepositories = async (repositories: RepositorySummary[]) => {
  server.use(
    http.get('/api/v1/catalog/repositories', () =>
      HttpResponse.json({ repositories })
    ),
    http.get('/api/v1/capabilities', () =>
      HttpResponse.json({
        formats: [{ name: 'raw', modes: ['hosted'] }],
        public_base_url: 'https://artifacts.example.com',
      })
    )
  );
  const user = userEvent.setup();
  render(
    <MemoryRouter>
      <RepositoriesView />
    </MemoryRouter>
  );
  return user;
};

const cardOf = async (name: string): Promise<HTMLElement> => {
  const item = (await screen.findByText(name)).closest('li');
  if (!item) throw new Error(`no card for ${name}`);
  return item as HTMLElement;
};

const openManage = async (
  user: ReturnType<typeof userEvent.setup>,
  name: string
) => {
  const card = await cardOf(name);
  await user.click(
    within(card).getByRole('button', {
      name: new RegExp(`Manage repository ${name}`),
    })
  );
  return card;
};

describe('repository management from the card', () => {
  beforeEach(() => {
    server.resetHandlers();
  });

  it('shows the current configuration before editing, with the other settings read-only and their reason', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      )
    );

    const card = await openManage(user, 'releases');

    // The served configuration is visible before anything is edited.
    expect(
      await within(card).findByText(/Configuration version 3/)
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/Last written 2026-12-17T10:00:00Z/)
    ).toBeInTheDocument();
    expect(within(card).getByLabelText(/Tags \(comma-separated\)/)).toHaveValue(
      'stable'
    );
    expect(
      within(card).getByRole('checkbox', { name: /integrity/ })
    ).toBeChecked();
    expect(
      within(card).getByRole('checkbox', { name: /scan/ })
    ).not.toBeChecked();
    expect(within(card).getByLabelText(/Policy version/)).toHaveValue('1');
    expect(
      within(card).getByText(/No publication freeze is declared/)
    ).toBeInTheDocument();

    // What the edit contract does not accept is shown, not hidden, and
    // its read-only reason is said.
    expect(within(card).getByText('proxy')).toBeInTheDocument();
    expect(
      within(card).getByText(/upstream\.example\.org/)
    ).toBeInTheDocument();
    expect(within(card).getByText(/\[REDACTED\]/)).toBeInTheDocument();
    expect(within(card).getByText('trust')).toBeInTheDocument();
    expect(
      within(card).getByText(
        /configuration API accepts changes only to tags, admission and freeze/i
      )
    ).toBeInTheDocument();

    // The declared hole for trusted publishers (HSP-527): present, and
    // no publisher action is offered yet.
    expect(
      within(card).getByRole('heading', { name: 'Trusted publishers' })
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/will live in this same card/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: /publisher/i })
    ).not.toBeInTheDocument();
  });

  it('saves tags with the read version and claims it only from the re-read', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    let patchBody: Record<string, unknown> | null = null;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.patch(
        '/api/v1/catalog/repositories/releases/configuration',
        async ({ request }) => {
          patchBody = (await request.json()) as Record<string, unknown>;
          stored.settings = {
            ...stored.settings,
            tags: patchBody.tags,
          };
          stored.version += 1;
          return HttpResponse.json(stored);
        }
      )
    );

    const card = await openManage(user, 'releases');
    const tags = await within(card).findByLabelText(/Tags \(comma-separated\)/);
    await user.clear(tags);
    await user.type(tags, 'beta, stable');
    await user.click(within(card).getByRole('button', { name: 'Save tags' }));

    await waitFor(() => expect(patchBody).not.toBeNull());
    expect(patchBody).toEqual({
      tags: ['beta', 'stable'],
      expected_version: 3,
    });

    expect(
      await within(card).findByText(
        /Tags saved\. The configuration was re-read/
      )
    ).toBeInTheDocument();
    expect(tags).toHaveValue('beta, stable');
  });

  it('does not claim a save that the re-read contradicts', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      // The PATCH answers 200 with the new tags, but the stored
      // configuration does not move: the re-read must win.
      http.patch(
        '/api/v1/catalog/repositories/releases/configuration',
        async ({ request }) => {
          const body = (await request.json()) as { tags?: unknown };
          return HttpResponse.json({
            ...stored,
            version: stored.version + 1,
            settings: { ...stored.settings, tags: body.tags },
          });
        }
      )
    );

    const card = await openManage(user, 'releases');
    const tags = await within(card).findByLabelText(/Tags \(comma-separated\)/);
    await user.clear(tags);
    await user.type(tags, 'beta');
    await user.click(within(card).getByRole('button', { name: 'Save tags' }));

    expect(
      await within(card).findByText(/does not show the change/)
    ).toBeInTheDocument();
    expect(tags).toHaveValue('stable');
    expect(within(card).queryByText(/Tags saved/)).not.toBeInTheDocument();
  });

  it('saves an admission declaration with the version that was read', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    let patchBody: Record<string, unknown> | null = null;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.patch(
        '/api/v1/catalog/repositories/releases/configuration',
        async ({ request }) => {
          patchBody = (await request.json()) as Record<string, unknown>;
          stored.settings = {
            ...stored.settings,
            admission: patchBody.admission,
          };
          stored.version += 1;
          return HttpResponse.json(stored);
        }
      )
    );

    const card = await openManage(user, 'releases');
    await user.click(
      await within(card).findByRole('checkbox', { name: /scan/ })
    );
    await user.click(
      within(card).getByRole('button', { name: 'Save admission' })
    );

    await waitFor(() => expect(patchBody).not.toBeNull());
    expect(patchBody).toEqual({
      admission: { required: ['integrity', 'scan'], policy_version: '1' },
      expected_version: 3,
    });
    expect(
      await within(card).findByText(
        /Admission saved\. The configuration was re-read/
      )
    ).toBeInTheDocument();
    expect(within(card).getByRole('checkbox', { name: /scan/ })).toBeChecked();
  });

  it('freezes with an explicit confirmation and reflects the re-read state, then releases', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    let putBody: Record<string, unknown> | null = null;
    let putIfMatch: string | null = null;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.put(
        '/api/v1/catalog/repositories/releases/freeze',
        async ({ request }) => {
          putIfMatch = request.headers.get('if-match');
          putBody = (await request.json()) as Record<string, unknown>;
          stored.settings = { ...stored.settings, freeze: putBody };
          stored.version += 1;
          return HttpResponse.json({
            repository: 'releases',
            frozen: true,
            changed: true,
          });
        }
      ),
      http.delete('/api/v1/catalog/repositories/releases/freeze', () => {
        delete stored.settings.freeze;
        stored.version += 1;
        return HttpResponse.json({
          repository: 'releases',
          frozen: false,
          changed: true,
        });
      })
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No publication freeze is declared/);
    await user.type(within(card).getByLabelText(/Reason/), 'release audit');
    await user.click(
      within(card).getByRole('button', { name: 'Freeze publications' })
    );

    // The confirmation names the consequence before anything is sent.
    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(/every publication will be refused/i)
    ).toBeInTheDocument();
    expect(putBody).toBeNull();
    await user.click(
      within(dialog).getByRole('button', { name: 'Freeze publications' })
    );

    await waitFor(() => expect(putBody).not.toBeNull());
    expect(putBody).toEqual({ scope: 'all', reason: 'release audit' });
    expect(putIfMatch).toBe('"3"');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());

    expect(
      await within(card).findByText(
        /The repository is frozen\. The configuration was re-read/
      )
    ).toBeInTheDocument();
    expect(within(card).getByText(/release audit/)).toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Release freeze' })
    ).toBeInTheDocument();

    await user.click(
      within(card).getByRole('button', { name: 'Release freeze' })
    );
    const releaseDialog = await screen.findByRole('dialog');
    expect(
      within(releaseDialog).getByText(/will accept publications again/i)
    ).toBeInTheDocument();
    await user.click(
      within(releaseDialog).getByRole('button', { name: 'Release freeze' })
    );

    expect(
      await within(card).findByText(
        /The freeze was released\. The configuration was re-read/
      )
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/No publication freeze is declared/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Release freeze' })
    ).not.toBeInTheDocument();
  });

  it('does not claim frozen when the re-read contradicts the freeze answer', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.put('/api/v1/catalog/repositories/releases/freeze', () =>
        HttpResponse.json({
          repository: 'releases',
          frozen: true,
          changed: true,
        })
      )
    );

    const card = await openManage(user, 'releases');
    await user.type(
      await within(card).findByLabelText(/Reason/),
      'release audit'
    );
    await user.click(
      within(card).getByRole('button', { name: 'Freeze publications' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Freeze publications' })
    );

    expect(
      await within(card).findByText(/does not show the change/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByText(/The repository is frozen\./)
    ).not.toBeInTheDocument();
    expect(
      within(card).getByText(/No publication freeze is declared/)
    ).toBeInTheDocument();
  });

  it('shows the refusal motive and stops offering freeze after a 403', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.put('/api/v1/catalog/repositories/releases/freeze', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    await user.type(
      await within(card).findByLabelText(/Reason/),
      'release audit'
    );
    await user.click(
      within(card).getByRole('button', { name: 'Freeze publications' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Freeze publications' })
    );

    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );

    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    // The refused action is no longer offered as operative.
    expect(
      within(card).queryByRole('button', { name: 'Freeze publications' })
    ).not.toBeInTheDocument();
    expect(within(card).getByText(/not offered/i)).toBeInTheDocument();
  });

  it('shows the refusal motive and stops offering the save after a 403 on tags', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.patch('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    const tags = await within(card).findByLabelText(/Tags \(comma-separated\)/);
    await user.clear(tags);
    await user.type(tags, 'beta');
    await user.click(within(card).getByRole('button', { name: 'Save tags' }));

    expect(await within(card).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(
      within(card).queryByRole('button', { name: 'Save tags' })
    ).not.toBeInTheDocument();
  });

  it('does not offer freeze on a repository the contract does not admit it for', async () => {
    const user = await renderRepositories([NPM_PROXY]);
    server.use(
      http.get('/api/v1/catalog/repositories/npmjs-proxy/configuration', () =>
        HttpResponse.json(
          storedConfiguration({
            repository: 'npmjs-proxy',
            settings: {
              proxy: {
                upstream: {
                  id: 'npmjs-proxy',
                  url: 'https://registry.npmjs.org/',
                },
              },
            },
          })
        )
      )
    );

    const card = await openManage(user, 'npmjs-proxy');
    expect(
      await within(card).findByText(
        /only served on hosted raw and npm repositories/i
      )
    ).toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Freeze publications' })
    ).not.toBeInTheDocument();
  });

  it('shows a refusal instead of a form when the configuration cannot be read', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    expect(await within(card).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(
      within(card).queryByLabelText(/Tags \(comma-separated\)/)
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Save tags' })
    ).not.toBeInTheDocument();
  });

  it('answers a stale version by showing the re-read configuration', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration();
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      ),
      http.patch(
        '/api/v1/catalog/repositories/releases/configuration',
        async ({ request }) => {
          const body = (await request.json()) as { expected_version?: unknown };
          if (body.expected_version !== stored.version) {
            return HttpResponse.text('stale', { status: 412 });
          }
          return HttpResponse.json(stored);
        }
      )
    );

    const card = await openManage(user, 'releases');
    const tags = await within(card).findByLabelText(/Tags \(comma-separated\)/);
    // The configuration moves under the editor between read and save.
    stored.settings = { ...stored.settings, tags: ['moved'] };
    stored.version = 9;
    await user.clear(tags);
    await user.type(tags, 'beta');
    await user.click(within(card).getByRole('button', { name: 'Save tags' }));

    expect(await within(card).findByRole('alert')).toHaveTextContent(
      /no longer what is stored/i
    );
    await waitFor(() => expect(tags).toHaveValue('moved'));
    expect(
      within(card).getByText(/Configuration version 9/)
    ).toBeInTheDocument();
  });
});
