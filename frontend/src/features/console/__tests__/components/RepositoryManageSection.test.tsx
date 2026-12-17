/**
 * The management of a repository from its own card (HSP-525), and the
 * trusted publishers that live in the same card (HSP-527).
 *
 * The card is the single door of the repository: the current
 * configuration is read before it is edited, the editable fields are
 * the ones the PATCH contract accepts (tags, admission, freeze), every
 * other served setting is shown read-only with its reason, and a save
 * is only claimed after the re-read confirms it. A refusal (403) shows
 * its motive and stops offering the refused action. The trusted
 * publishers are read from their own registry and shown exactly as
 * served — the contract carries no validity field, so none is shown —
 * and registering or removing one is confirmed before it is sent and
 * claimed only from the re-read.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';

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

/** One previewed configuration action, as the service serves it. */
type StoredConfigurationAction =
  | { kind: 'available' }
  | { kind: 'unavailable'; reason: string };

/** A served configuration the fake server keeps and mutates. */
interface StoredConfiguration {
  repository: string;
  version: number;
  updated_at: string;
  settings: Record<string, unknown>;
  actions: {
    tags: StoredConfigurationAction;
    admission: StoredConfigurationAction;
    freeze: StoredConfigurationAction;
  };
}

/** Every action previewed available: the fully permitted profile. */
const allActionsAvailable: StoredConfiguration['actions'] = {
  tags: { kind: 'available' },
  admission: { kind: 'available' },
  freeze: { kind: 'available' },
};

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
  actions: allActionsAvailable,
  ...overrides,
});

/** A served trusted publisher the fake registry keeps and mutates. */
const storedPublisher = (
  overrides: Record<string, unknown> = {}
): Record<string, unknown> => ({
  id: 'ci-release',
  account: 'acct-1',
  repository: 'releases',
  issuer: 'https://token.actions.githubusercontent.com',
  audience: 'hodei',
  jwks_url: 'https://token.actions.githubusercontent.com/.well-known/jwks.json',
  subject: 'repo:owner/repo:ref:refs/tags/v1',
  claims: { ref: 'refs/heads/main' },
  created_by: 'user-1',
  created_at: '2026-12-17T09:00:00Z',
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
    ),
    http.get('/api/v1/trusted-publishers/:repository', () =>
      HttpResponse.json([])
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

/** Fills the publisher registration form with one exact OIDC binding. */
const fillPublisherForm = async (
  user: ReturnType<typeof userEvent.setup>,
  card: HTMLElement,
  overrides: { id?: string; claims?: string } = {}
) => {
  await user.type(
    within(card).getByLabelText(/Publisher ID/),
    overrides.id ?? 'ci-release'
  );
  await user.type(
    within(card).getByLabelText(/^Issuer$/),
    'https://token.actions.githubusercontent.com'
  );
  await user.type(within(card).getByLabelText(/^Audience$/), 'hodei');
  await user.type(
    within(card).getByLabelText(/JWKS URL/),
    'https://token.actions.githubusercontent.com/.well-known/jwks.json'
  );
  await user.type(
    within(card).getByLabelText(/^Subject$/),
    'repo:owner/repo:ref:refs/tags/v1'
  );
  if (overrides.claims) {
    await user.type(
      within(card).getByLabelText(/Pinned claims/),
      overrides.claims
    );
  }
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

    // The trusted publishers (HSP-527) live in this same card: the
    // empty registry is said, and the registration form is offered.
    expect(
      within(card).getByRole('heading', { name: 'Trusted publishers' })
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/No trusted publisher is registered/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByText(/will live in this same card/)
    ).not.toBeInTheDocument();
    expect(within(card).getByLabelText(/Publisher ID/)).toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Register publisher' })
    ).toBeDisabled();
    expect(
      within(card).queryByRole('button', { name: /Remove publisher/ })
    ).not.toBeInTheDocument();
  });

  it('shows the served values without any form to a read-only profile, with the reason beside each action', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration({
      actions: {
        tags: {
          kind: 'unavailable',
          reason: 'Your principal may not change the tags of this repository.',
        },
        admission: {
          kind: 'unavailable',
          reason:
            'Your principal may not change the admission of this repository.',
        },
        freeze: {
          kind: 'unavailable',
          reason: 'Your principal may not freeze or release this repository.',
        },
      },
    });
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      )
    );

    const card = await openManage(user, 'releases');

    // Reading needs no write permission: every served value is shown.
    expect(
      await within(card).findByText(/Current tags: stable/)
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/Current admission: requires integrity/)
    ).toBeInTheDocument();
    expect(
      within(card).getByText(/No publication freeze is declared/)
    ).toBeInTheDocument();

    // No form is offered for any action, each one stays visible
    // disabled with its own reason beside it —no 403 was provoked.
    expect(
      within(card).queryByLabelText(/Tags \(comma-separated\)/)
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Save tags' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-tags-permission-reason')
    ).toHaveTextContent(
      'Your principal may not change the tags of this repository.'
    );
    expect(
      within(card).queryByRole('checkbox', { name: /integrity/ })
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Save admission' })
    ).toBeDisabled();
    expect(
      within(card).getByRole('button', { name: 'Remove admission' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-admission-permission-reason')
    ).toHaveTextContent(
      'Your principal may not change the admission of this repository.'
    );
    expect(
      within(card).queryByTestId('repository-manage-freeze-scope')
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Freeze publications' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-freeze-permission-reason')
    ).toHaveTextContent(
      'Your principal may not freeze or release this repository.'
    );
  });

  it('offers only the freeze to a profile that may only freeze', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration({
      actions: {
        tags: {
          kind: 'unavailable',
          reason: 'Your principal may not change the tags of this repository.',
        },
        admission: {
          kind: 'unavailable',
          reason:
            'Your principal may not change the admission of this repository.',
        },
        freeze: { kind: 'available' },
      },
    });
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      )
    );

    const card = await openManage(user, 'releases');

    await within(card).findByText(/Configuration version 3/);
    expect(
      within(card).getByRole('button', { name: 'Save tags' })
    ).toBeDisabled();
    expect(
      within(card).getByRole('button', { name: 'Save admission' })
    ).toBeDisabled();
    expect(
      within(card).queryByTestId('repository-manage-freeze-permission-reason')
    ).not.toBeInTheDocument();

    // The freeze form is offered and its action can be prepared.
    await user.type(
      within(card).getByTestId('repository-manage-freeze-reason'),
      'release audit'
    );
    expect(
      within(card).getByRole('button', { name: 'Freeze publications' })
    ).not.toBeDisabled();
  });

  it('offers only tags and admission to a profile that may not freeze', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration({
      actions: {
        tags: { kind: 'available' },
        admission: { kind: 'available' },
        freeze: {
          kind: 'unavailable',
          reason: 'Your principal may not freeze or release this repository.',
        },
      },
    });
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      )
    );

    const card = await openManage(user, 'releases');

    await within(card).findByText(/Configuration version 3/);
    expect(
      within(card).getByLabelText(/Tags \(comma-separated\)/)
    ).toBeInTheDocument();
    expect(
      within(card).getByRole('checkbox', { name: /integrity/ })
    ).toBeInTheDocument();
    expect(
      within(card).queryByTestId('repository-manage-freeze-scope')
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Freeze publications' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-freeze-permission-reason')
    ).toHaveTextContent(
      'Your principal may not freeze or release this repository.'
    );
  });

  it('governs tags and admission independently of each other', async () => {
    const user = await renderRepositories([RELEASES]);
    const stored = storedConfiguration({
      actions: {
        tags: { kind: 'available' },
        admission: {
          kind: 'unavailable',
          reason:
            'Your principal may not change the admission of this repository.',
        },
        freeze: {
          kind: 'unavailable',
          reason: 'Your principal may not freeze or release this repository.',
        },
      },
    });
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(stored)
      )
    );

    const card = await openManage(user, 'releases');

    await within(card).findByText(/Configuration version 3/);
    expect(
      within(card).getByLabelText(/Tags \(comma-separated\)/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByRole('checkbox', { name: /integrity/ })
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Save admission' })
    ).toBeDisabled();
  });

  it('presents every action without authorization when the read carries no conclusive preview', async () => {
    const user = await renderRepositories([RELEASES]);
    const withoutActions: Record<string, unknown> = {
      ...storedConfiguration(),
    };
    delete withoutActions.actions;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(withoutActions)
      )
    );

    const card = await openManage(user, 'releases');

    // The values are still read; the absence of a preview is not a permit.
    expect(
      await within(card).findByText(/Current tags: stable/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByLabelText(/Tags \(comma-separated\)/)
    ).not.toBeInTheDocument();
    expect(
      within(card).getByRole('button', { name: 'Save tags' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-tags-permission-reason')
    ).toHaveTextContent('Tags change permission could not be checked.');
    expect(
      within(card).getByRole('button', { name: 'Save admission' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-admission-permission-reason')
    ).toHaveTextContent('Admission change permission could not be checked.');
    expect(
      within(card).getByRole('button', { name: 'Freeze publications' })
    ).toBeDisabled();
    expect(
      within(card).getByTestId('repository-manage-freeze-permission-reason')
    ).toHaveTextContent('Freeze permission could not be checked.');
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

  it('lists the trusted publishers exactly as the contract serves them, without inventing a validity', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json([
          storedPublisher(),
          storedPublisher({
            id: 'nightly',
            account: 'acct-2',
            issuer: 'https://gitlab.example.org',
            audience: 'gitlab-aud',
            jwks_url: 'https://gitlab.example.org/.well-known/jwks.json',
            claims: undefined,
            subject: 'repo:owner/repo:workflow:nightly',
            created_by: 'user-2',
            created_at: '2026-12-16T09:00:00Z',
          }),
        ])
      )
    );

    const card = await openManage(user, 'releases');

    // Every served field of the first publisher is readable in the card.
    expect(await within(card).findByText('ci-release')).toBeInTheDocument();
    expect(
      within(card).getByText('https://token.actions.githubusercontent.com')
    ).toBeInTheDocument();
    expect(within(card).getByText('hodei')).toBeInTheDocument();
    expect(
      within(card).getByText(
        'https://token.actions.githubusercontent.com/.well-known/jwks.json'
      )
    ).toBeInTheDocument();
    expect(
      within(card).getByText('repo:owner/repo:ref:refs/tags/v1')
    ).toBeInTheDocument();
    expect(within(card).getByText('ref=refs/heads/main')).toBeInTheDocument();
    expect(within(card).getByText('acct-1')).toBeInTheDocument();
    expect(within(card).getAllByText('releases').length).toBeGreaterThan(0);
    expect(within(card).getByText('user-1')).toBeInTheDocument();
    expect(within(card).getByText('2026-12-17T09:00:00Z')).toBeInTheDocument();

    // The second publisher declares no pinned claims, and no row says so
    // as an invented claim: exactly one pinned-claims value is shown.
    expect(within(card).getByText('nightly')).toBeInTheDocument();
    expect(within(card).getAllByText('ref=refs/heads/main')).toHaveLength(1);

    // The contract carries no validity or expiry for a publisher, so
    // the card shows none: registration time is never validity.
    expect(within(card).queryByText(/expir/i)).not.toBeInTheDocument();
    expect(within(card).queryByText(/valid until/i)).not.toBeInTheDocument();
    expect(within(card).queryByText(/vigenc/i)).not.toBeInTheDocument();
  });

  it('registers a publisher with an explicit confirmation and claims it only from the re-read', async () => {
    const user = await renderRepositories([RELEASES]);
    const registry: Record<string, unknown>[] = [];
    let putBody: Record<string, unknown> | null = null;
    let putParams: Record<string, string> | null = null;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json(registry)
      ),
      http.put(
        '/api/v1/trusted-publishers/:repository/:id',
        async ({ params, request }) => {
          putParams = params as Record<string, string>;
          putBody = (await request.json()) as Record<string, unknown>;
          const record = storedPublisher({
            id: params.id,
            issuer: putBody.issuer,
            audience: putBody.audience,
            jwks_url: putBody.jwks_url,
            subject: putBody.subject,
            claims: putBody.claims,
          });
          registry.push(record);
          return HttpResponse.json(record);
        }
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No trusted publisher is registered/);
    await fillPublisherForm(user, card, { claims: 'ref=refs/heads/main' });
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );

    // The confirmation names the binding before anything is sent.
    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(/will let the identity with issuer/)
    ).toBeInTheDocument();
    // The ID is new in the re-read registry: no replacement is warned.
    expect(
      within(dialog).queryByText(/will be replaced/i)
    ).not.toBeInTheDocument();
    expect(
      within(dialog).getByText('repo:owner/repo:ref:refs/tags/v1')
    ).toBeInTheDocument();
    expect(putBody).toBeNull();
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    await waitFor(() => expect(putBody).not.toBeNull());
    expect(putParams).toEqual({ repository: 'releases', id: 'ci-release' });
    expect(putBody).toEqual({
      issuer: 'https://token.actions.githubusercontent.com',
      audience: 'hodei',
      jwks_url:
        'https://token.actions.githubusercontent.com/.well-known/jwks.json',
      subject: 'repo:owner/repo:ref:refs/tags/v1',
      claims: { ref: 'refs/heads/main' },
    });
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());

    expect(
      await within(card).findByText(
        /Publisher registered\. The trusted publishers were re-read/
      )
    ).toBeInTheDocument();
    expect(within(card).getByText('ci-release')).toBeInTheDocument();
    // The confirmed form is cleared: the binding now lives in the list.
    expect(within(card).getByLabelText(/Publisher ID/)).toHaveValue('');
  });

  it('warns that an existing publisher ID will be replaced in the confirmation dialog', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json([
          storedPublisher({
            issuer: 'https://old-issuer.example.org',
            subject: 'repo:owner/repo:ref:refs/heads/old',
          }),
        ])
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText('ci-release');
    await fillPublisherForm(user, card);
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );

    // The final confirmation says expressly that the read binding is
    // replaced, and names its current issuer and subject, not the typed ones.
    const dialog = await screen.findByRole('dialog');
    const warning = await within(dialog).findByText(/will be replaced/i);
    expect(warning).toHaveTextContent(
      'An existing publisher with this ID will be replaced'
    );
    expect(warning).toHaveTextContent('https://old-issuer.example.org');
    expect(warning).toHaveTextContent('repo:owner/repo:ref:refs/heads/old');
  });

  it('shows the maximum-publishers motive on a 409 instead of saying it already exists', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      // The backend motive for a full registry, as plain text (the
      // publishers handler answers it verbatim with the 409).
      http.put('/api/v1/trusted-publishers/:repository/:id', () =>
        HttpResponse.text(
          'the repository has the maximum number of trusted publishers',
          { status: 409 }
        )
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No trusted publisher is registered/);
    await fillPublisherForm(user, card);
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    const alert = await within(dialog).findByRole('alert');
    expect(alert).toHaveTextContent(
      'the repository has the maximum number of trusted publishers'
    );
    expect(alert.textContent).not.toContain('It already exists');
  });

  it('shows the maximum-publishers motive on a 409 with no server text', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.put('/api/v1/trusted-publishers/:repository/:id', () =>
        HttpResponse.text('', { status: 409 })
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No trusted publisher is registered/);
    await fillPublisherForm(user, card);
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    const alert = await within(dialog).findByRole('alert');
    expect(alert).toHaveTextContent('maximum number of trusted publishers');
    expect(alert.textContent).not.toContain('It already exists');
  });

  it('does not claim a registration that the re-read contradicts', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json([])
      ),
      // The PUT answers 200 with the stored binding, but the registry
      // does not move: the re-read must win.
      http.put(
        '/api/v1/trusted-publishers/:repository/:id',
        async ({ params, request }) => {
          const body = (await request.json()) as Record<string, unknown>;
          return HttpResponse.json(storedPublisher({ id: params.id, ...body }));
        }
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No trusted publisher is registered/);
    await fillPublisherForm(user, card);
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    expect(
      await within(card).findByText(/does not show the change/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByText(/Publisher registered\. The/)
    ).not.toBeInTheDocument();
    expect(
      within(card).getByText(/No trusted publisher is registered/)
    ).toBeInTheDocument();
  });

  it('removes a publisher after a confirmation that names the consequence, and it is gone on re-read', async () => {
    const user = await renderRepositories([RELEASES]);
    const registry: Record<string, unknown>[] = [storedPublisher()];
    let deleteParams: Record<string, string> | null = null;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json(registry)
      ),
      http.delete(
        '/api/v1/trusted-publishers/:repository/:id',
        ({ params }) => {
          deleteParams = params as Record<string, string>;
          const index = registry.findIndex(p => p.id === params.id);
          if (index >= 0) registry.splice(index, 1);
          return new HttpResponse(null, { status: 204 });
        }
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText('ci-release');
    await user.click(
      within(card).getByRole('button', { name: 'Remove publisher ci-release' })
    );

    // The confirmation names who loses the ability to publish, and
    // nothing is sent before it is confirmed.
    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText(/will no longer be able to publish/)
    ).toBeInTheDocument();
    expect(
      within(dialog).getAllByText(
        /https:\/\/token\.actions\.githubusercontent\.com/
      ).length
    ).toBeGreaterThan(0);
    expect(
      within(dialog).getByText('repo:owner/repo:ref:refs/tags/v1')
    ).toBeInTheDocument();
    expect(deleteParams).toBeNull();
    await user.click(
      within(dialog).getByRole('button', { name: 'Remove publisher' })
    );

    await waitFor(() => expect(deleteParams).not.toBeNull());
    expect(deleteParams).toEqual({
      repository: 'releases',
      id: 'ci-release',
    });
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());

    expect(
      await within(card).findByText(
        /Publisher removed\. The trusted publishers were re-read/
      )
    ).toBeInTheDocument();
    // A confirmed removal leaves no trace on the re-read list.
    await waitFor(() =>
      expect(within(card).queryByText('ci-release')).not.toBeInTheDocument()
    );
    expect(
      within(card).getByText(/No trusted publisher is registered/)
    ).toBeInTheDocument();
  });

  it('does not claim a removal that the re-read contradicts', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json([storedPublisher()])
      ),
      // The DELETE answers 204, but the registry still holds the
      // publisher: the re-read must win over the answer.
      http.delete(
        '/api/v1/trusted-publishers/:repository/:id',
        () => new HttpResponse(null, { status: 204 })
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText('ci-release');
    await user.click(
      within(card).getByRole('button', { name: 'Remove publisher ci-release' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Remove publisher' })
    );

    expect(
      await within(card).findByText(/does not show the change/)
    ).toBeInTheDocument();
    expect(
      within(card).queryByText(/Publisher removed\. The/)
    ).not.toBeInTheDocument();
    expect(within(card).getByText('ci-release')).toBeInTheDocument();
  });

  it('shows the refusal motive without a form when the publishers cannot be read', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    expect(await within(card).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Register publisher' })
    ).not.toBeInTheDocument();
  });

  it('stops offering registration after a 403 on register, until the card is reopened', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.put('/api/v1/trusted-publishers/:repository/:id', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText(/No trusted publisher is registered/);
    await fillPublisherForm(user, card);
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    // The refused action is no longer offered as operative.
    expect(
      within(card).queryByRole('button', { name: 'Register publisher' })
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(within(card).getByText(/not offered/i)).toBeInTheDocument();

    // Closing and reopening the management offers it again.
    await user.click(
      within(card).getByRole('button', { name: /Manage repository releases/ })
    );
    await user.click(
      within(card).getByRole('button', { name: /Manage repository releases/ })
    );
    expect(
      await within(card).findByLabelText(/Publisher ID/)
    ).toBeInTheDocument();
  });

  it('stops offering removal after a 403 on remove', async () => {
    const user = await renderRepositories([RELEASES]);
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        HttpResponse.json([storedPublisher()])
      ),
      http.delete('/api/v1/trusted-publishers/:repository/:id', () =>
        HttpResponse.text('forbidden', { status: 403 })
      )
    );

    const card = await openManage(user, 'releases');
    await within(card).findByText('ci-release');
    await user.click(
      within(card).getByRole('button', { name: 'Remove publisher ci-release' })
    );
    const dialog = await screen.findByRole('dialog');
    await user.click(
      within(dialog).getByRole('button', { name: 'Remove publisher' })
    );

    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    expect(
      within(card).queryByRole('button', { name: /Remove publisher/ })
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Register publisher' })
    ).not.toBeInTheDocument();
    expect(within(card).getByText(/not offered/i)).toBeInTheDocument();
    // The re-read list itself stays visible: reading was not refused.
    expect(within(card).getByText('ci-release')).toBeInTheDocument();
  });

  it('does not list or offer publishers on a repository the registry does not serve', async () => {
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
      await within(card).findByText(/only served on raw and Maven 2/i)
    ).toBeInTheDocument();
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Register publisher' })
    ).not.toBeInTheDocument();
  });

  /** Opens the releases card with the given capabilities and registry answers. */
  const renderReleasesWithPublishers = async (
    capabilities: Record<string, unknown>,
    publishersHandler: Parameters<typeof http.get>[1]
  ) => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({ repositories: [RELEASES] })
      ),
      http.get('/api/v1/capabilities', () => HttpResponse.json(capabilities)),
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', publishersHandler)
    );
    const user = userEvent.setup();
    const view = render(
      <MemoryRouter>
        <RepositoriesView />
      </MemoryRouter>
    );
    const card = await openManage(user, 'releases');
    return { user, card, unmount: view.unmount };
  };

  const publishersAvailable = {
    formats: [{ name: 'raw', modes: ['hosted'] }],
    deployment: { trusted_publishers: { available: true } },
    actions: [],
  };

  it('explains declared-disabled trusted publishers before reading and never calls the registry', async () => {
    let publisherGets = 0;
    const { card } = await renderReleasesWithPublishers(
      {
        formats: [{ name: 'raw', modes: ['hosted'] }],
        deployment: {
          trusted_publishers: {
            available: false,
            reason: 'trusted publishers are not configured in this deployment',
          },
        },
        actions: [],
      },
      () => {
        publisherGets += 1;
        return HttpResponse.json(
          { error: 'unavailable', message: 'not configured' },
          { status: 501 }
        );
      }
    );

    expect(
      await within(card).findByTestId('trusted-publishers-service-disabled')
    ).toHaveTextContent(
      'trusted publishers are not configured in this deployment'
    );
    expect(publisherGets).toBe(0);
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: 'Register publisher' })
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: /Copy support summary/ })
    ).not.toBeInTheDocument();
  });

  it('keeps a 501 publisher answer unknown: not disabled, no retry offered, no automatic repetition', async () => {
    let publisherGets = 0;
    const { user, card } = await renderReleasesWithPublishers(
      publishersAvailable,
      () => {
        publisherGets += 1;
        return HttpResponse.json(
          {
            error: 'unavailable',
            message: 'not implemented',
            correlation_id: 'req-pub-501',
          },
          { status: 501 }
        );
      }
    );

    expect(
      await within(card).findByTestId('trusted-publishers-unknown')
    ).toHaveTextContent('does not prove the service is disabled');
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    await user.click(
      within(card).getByRole('button', { name: /Copy support summary/ })
    );
    expect(writeText).toHaveBeenCalledWith(
      [
        'Hodei console failure',
        'Operation: Loading the trusted publishers',
        'Status: 501',
        'Reference: req-pub-501',
      ].join('\n')
    );
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: undefined,
    });
    expect(
      within(card).queryByTestId('trusted-publishers-service-disabled')
    ).toBeNull();
    expect(
      within(card).queryByRole('button', { name: /Try again/ })
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(publisherGets).toBe(1);
  });

  it('offers no registration when the publisher read is denied, and tells absence apart', async () => {
    const denied = await renderReleasesWithPublishers(publishersAvailable, () =>
      HttpResponse.json(
        { error: 'permission', message: 'denied' },
        { status: 403 }
      )
    );
    expect(await within(denied.card).findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(
      within(denied.card).getByText(/may not manage trusted publishers/)
    ).toBeInTheDocument();
    expect(
      within(denied.card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(
      within(denied.card).queryByRole('button', { name: /Try again/ })
    ).not.toBeInTheDocument();
    denied.unmount();

    const absent = await renderReleasesWithPublishers(publishersAvailable, () =>
      HttpResponse.json(
        { error: 'absence', message: 'absent' },
        { status: 404 }
      )
    );
    expect(await within(absent.card).findByRole('alert')).toHaveTextContent(
      'There is nothing here'
    );
    expect(
      within(absent.card).getByText(/not a permission refusal/)
    ).toBeInTheDocument();
  });

  it('verifies the real empty publisher list when the service is configured', async () => {
    const { card } = await renderReleasesWithPublishers(
      publishersAvailable,
      () => HttpResponse.json([])
    );

    expect(
      await within(card).findByText(
        'No trusted publisher is registered for this repository.'
      )
    ).toBeInTheDocument();
    expect(within(card).getByLabelText(/Publisher ID/)).toBeInTheDocument();
  });

  it('offers a retry for a transient publisher read failure, and the retry verifies the list', async () => {
    let publisherGets = 0;
    const { user, card } = await renderReleasesWithPublishers(
      publishersAvailable,
      () => {
        publisherGets += 1;
        return publisherGets <= 4
          ? HttpResponse.json(
              { error: 'unavailable', message: 'cannot answer' },
              { status: 503 }
            )
          : HttpResponse.json([]);
      }
    );

    expect(
      await within(card).findByTestId(
        'trusted-publishers-transient',
        {},
        { timeout: 15000 }
      )
    ).toBeInTheDocument();
    await user.click(within(card).getByRole('button', { name: /Try again/ }));

    expect(
      await within(card).findByText(
        'No trusted publisher is registered for this repository.'
      )
    ).toBeInTheDocument();
    expect(publisherGets).toBe(5);
  }, 20000);

  it('keeps the publishers already read when the re-read after a registration fails', async () => {
    const user = await renderRepositories([RELEASES]);
    let failReads = false;
    server.use(
      http.get('/api/v1/catalog/repositories/releases/configuration', () =>
        HttpResponse.json(storedConfiguration())
      ),
      http.get('/api/v1/trusted-publishers/releases', () =>
        failReads
          ? HttpResponse.json(
              { error: 'unavailable', message: 'cannot answer' },
              { status: 503 }
            )
          : HttpResponse.json([storedPublisher()])
      ),
      http.put(
        '/api/v1/trusted-publishers/:repository/:id',
        async ({ params, request }) => {
          const putBody = (await request.json()) as Record<string, unknown>;
          return HttpResponse.json(
            storedPublisher({
              id: params.id,
              issuer: putBody.issuer,
              audience: putBody.audience,
              jwks_url: putBody.jwks_url,
              subject: putBody.subject,
              claims: putBody.claims,
            })
          );
        }
      )
    );

    const card = await openManage(user, 'releases');
    expect(await within(card).findByText('ci-release')).toBeInTheDocument();
    await fillPublisherForm(user, card, { id: 'nightly' });
    await user.click(
      within(card).getByRole('button', { name: 'Register publisher' })
    );
    const dialog = await screen.findByRole('dialog');
    // The registration is answered, but every re-read from now on
    // fails: the settle after the write cannot confirm the new state.
    failReads = true;
    await user.click(
      within(dialog).getByRole('button', { name: 'Register publisher' })
    );

    expect(
      await within(card).findByTestId(
        'trusted-publishers-transient',
        {},
        { timeout: 20000 }
      )
    ).toBeInTheDocument();
    // What was already read stays visible beside the notice, and no
    // write is offered while the registry cannot be re-read.
    expect(within(card).getByText('ci-release')).toBeInTheDocument();
    expect(
      within(card).queryByLabelText(/Publisher ID/)
    ).not.toBeInTheDocument();
    expect(
      within(card).queryByRole('button', { name: /Remove publisher/ })
    ).not.toBeInTheDocument();
  }, 30000);
});
