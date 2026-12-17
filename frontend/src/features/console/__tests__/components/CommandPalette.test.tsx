/**
 * The command palette (Ctrl-K / Cmd-K) over the single action registry.
 *
 * Only the HTTP boundary is mocked (MSW, as in the browser tests):
 * the palette reads repositories and artifacts through the same
 * clients and queries the screens use, and its pages, actions
 * and requirements come from the real registry.
 *
 * What is measured is the contract of the task: it opens with
 * Ctrl-K or Cmd-K from anywhere authenticated, filters by partial text
 * across pages, repositories and artifacts, moves with the arrow
 * keys, executes with Enter, closes with Escape returning focus
 * to where it was, traps focus while open, shows blocked entries
 * with lock and reason without ever executing them, and leaves
 * ordinary navigation and typing untouched while closed.
 */

import { http, HttpResponse } from 'msw';
import { screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { CommandPalette } from '../../components/CommandPalette';
import { Modal, ModalContent, ModalTitle } from '@/components/ui/Modal';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import { useAuthStore } from '@/shared/stores/auth.store';

/** A repository the catalog list serves. */
const theRepository = {
  name: 'libs',
  format: 'pypi',
  mode: 'hosted',
  channel: 'open',
};

/** An artifact the search serves for the text `libs`. */
const theHit = {
  repository: 'libs',
  format: 'pypi',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
  size_bytes: 2048,
  trust_state: 'trusted',
  updated_at: '2026-11-17T00:00:00Z',
};

const capabilitiesHandler = (tokenAvailable: boolean) =>
  http.get('/api/v1/capabilities', () =>
    HttpResponse.json({
      deployment: {
        token_management: tokenAvailable,
        profile_management: true,
      },
      actions: [],
      formats: [],
    })
  );

const Harness = () => {
  const location = useLocation();
  return (
    <>
      <output data-testid="palette-location">
        {location.pathname}
        {location.search}
      </output>
      <button type="button">Focus before palette</button>
      <input aria-label="Ordinary field" />
      {/* The landmark the layout renders around every screen; the
          palette fallback target when the invoker is gone. */}
      <main id="main-content" tabIndex={-1} aria-label="Main content" />
      <CommandPalette />
      <Routes>
        <Route
          path="*"
          element={
            location.pathname === '/' ? (
              <>
                <div>Current screen</div>
                <button type="button">Page invoker</button>
              </>
            ) : (
              <div>Current screen</div>
            )
          }
        />
      </Routes>
    </>
  );
};

const renderPalette = () =>
  render(
    <MemoryRouter initialEntries={['/']}>
      <Harness />
    </MemoryRouter>
  );

const openPalette = async (user: ReturnType<typeof userEvent.setup>) => {
  await user.keyboard('{Control>}k{/Control}');
  return await screen.findByRole('combobox', {
    name: /Search pages, actions, repositories and artifacts/,
  });
};

const openPaletteWithCmd = async (user: ReturnType<typeof userEvent.setup>) => {
  await user.keyboard('{Meta>}k{/Meta}');
  return await screen.findByRole('combobox', {
    name: /Search pages, actions, repositories and artifacts/,
  });
};

beforeEach(() => {
  useAuthStore.setState({
    administrativeCapability: 'granted',
    token: 'palette-test-token',
    isAuthenticated: true,
  });
  server.use(
    capabilitiesHandler(true),
    http.get('/api/v1/catalog/repositories', () =>
      HttpResponse.json({ repositories: [theRepository] })
    ),
    http.get('/api/v1/search', ({ request }) => {
      const text = new URL(request.url).searchParams.get('text') ?? '';
      const matches = text.includes('libs');
      return HttpResponse.json({
        total: matches ? 1 : 0,
        more: false,
        limit: 8,
        offset: 0,
        results: matches ? [theHit] : [],
      });
    })
  );
});

afterEach(() => {
  useAuthStore.setState({
    administrativeCapability: 'unknown',
    token: null,
    user: null,
    isAuthenticated: false,
  });
});

describe('CommandPalette', () => {
  it('opens with Ctrl-K, focuses the search input and traps focus inside', async () => {
    const user = userEvent.setup();
    renderPalette();

    const input = await openPalette(user);

    expect(input).toHaveFocus();
    expect(
      screen.getByRole('dialog', { name: 'Command palette' })
    ).toBeInTheDocument();
    expect(input).toHaveAttribute('aria-expanded', 'true');
    expect(input).toHaveAttribute('aria-controls', 'command-palette-listbox');
    expect(
      screen.getByRole('listbox', { name: 'Command results' })
    ).toBeInTheDocument();

    await user.tab();
    const dialog = screen.getByRole('dialog', { name: 'Command palette' });
    expect(dialog).toContainElement(document.activeElement as HTMLElement);
  });

  it('does not open on plain typing or other shortcuts, and leaves the ordinary field alone', async () => {
    const user = userEvent.setup();
    renderPalette();
    const field = screen.getByLabelText('Ordinary field');

    await user.click(field);
    await user.type(field, 'k');
    expect(field).toHaveValue('k');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    await user.keyboard('{Control>}x{/Control}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('does not open on top of another modal that owns the screen', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter initialEntries={['/']}>
        <CommandPalette />
        <Modal open>
          <ModalContent>
            <ModalTitle>Ordinary modal</ModalTitle>
            <input aria-label="Modal field" />
          </ModalContent>
        </Modal>
      </MemoryRouter>
    );
    await screen.findByRole('dialog', { name: 'Ordinary modal' });

    await user.keyboard('{Control>}k{/Control}');

    expect(
      screen.queryByRole('combobox', { name: /Search pages/ })
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole('dialog', { name: 'Ordinary modal' })
    ).toBeInTheDocument();
  });

  it('opens with Ctrl-K from inside an ordinary input', async () => {
    const user = userEvent.setup();
    renderPalette();
    const field = screen.getByLabelText('Ordinary field');

    await user.click(field);
    const input = await openPalette(user);
    expect(input).toHaveFocus();
  });

  it('closes with Escape and returns focus to the element that had it', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    expect(before).toHaveFocus();
    await openPalette(user);
    await user.keyboard('{Escape}');

    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('returns focus to the invoker after activating an item with Enter', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    const input = await openPalette(user);
    await user.type(input, 'freez');
    await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('returns focus to the invoker after clicking an item', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    const input = await openPalette(user);
    await user.type(input, 'freez');
    const freeze = await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });

    await user.click(freeze);
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('returns focus to the invoker when closed by clicking outside', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    await openPalette(user);

    const overlay = screen.getByRole('dialog')
      .previousElementSibling as HTMLElement;
    await user.click(overlay);
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('returns focus to the invoker when closed with the Close button', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    await openPalette(user);

    await user.click(screen.getByRole('button', { name: 'Close' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('lands focus on the main landmark when activation navigates away from the invoker', async () => {
    const user = userEvent.setup();
    renderPalette();
    const invoker = screen.getByRole('button', { name: 'Page invoker' });
    const main = screen.getByRole('main', { name: 'Main content' });

    await user.click(invoker);
    const input = await openPalette(user);
    await user.type(input, 'freez');
    await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    // The invoker belonged to the screen left behind.
    expect(invoker.isConnected).toBe(false);
    await waitFor(() => expect(main).toHaveFocus());
  });

  it('moves with the arrow keys and executes the active page with Enter', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    const repositories = await screen.findByRole('option', {
      name: /Repositories\. Pages/,
    });
    await user.keyboard('{ArrowDown}');
    expect(input).toHaveAttribute('aria-activedescendant', repositories.id);
    expect(repositories).toHaveAttribute('aria-selected', 'true');

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('filters pages and actions by partial text and executes the freeze action surface', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'freez');
    const freeze = await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });
    expect(
      screen.queryByRole('option', { name: /Overview\. Pages/ })
    ).not.toBeInTheDocument();

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    expect(freeze).toBeDefined();
  });

  it('ranks the action whose title the query prefixes above a page that only mentions it', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'freeze');
    const freeze = await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });
    const options = screen.getAllByRole('option');
    const labels = options.map(option => option.getAttribute('aria-label'));

    // First highlighted result is the exact action, not the
    // Repositories page whose description mentions freezes.
    expect(options[0]).toBe(freeze);
    expect(freeze).toHaveAttribute('aria-selected', 'true');
    expect(input).toHaveAttribute('aria-activedescendant', freeze.id);
    const freezeIndex = labels.findIndex(label =>
      label?.startsWith('Freeze or unfreeze a repository')
    );
    const pageIndex = labels.findIndex(label =>
      label?.startsWith('Repositories. Pages')
    );
    expect(pageIndex).toBeGreaterThan(freezeIndex);
    // Groups are kept, in the ranked order.
    expect(screen.getByText('Actions')).toBeInTheDocument();
    expect(screen.getByText('Pages')).toBeInTheDocument();

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
  });

  it('ranks an exact title query on that title', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'Freeze or unfreeze a repository');
    const freeze = await screen.findByRole('option', {
      name: /Freeze or unfreeze a repository\. Actions/,
    });
    const options = screen.getAllByRole('option');

    expect(options[0]).toBe(freeze);
    expect(input).toHaveAttribute('aria-activedescendant', freeze.id);
  });

  it('paints each group header once for a query whose kinds used to interlace', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    // 'trusted' used to render Actions, Pages, Actions: the flat
    // tier ranking interleaved kinds and the header-by-run painting
    // repeated the Actions header. Group ranking keeps one block
    // per group, the winning group (Actions) first.
    await user.type(input, 'trusted');
    const manage = await screen.findByRole('option', {
      name: /Manage trusted publishers\. Actions/,
    });
    expect(screen.getAllByText('Actions')).toHaveLength(1);
    expect(screen.getAllByText('Pages')).toHaveLength(1);
    const options = screen.getAllByRole('option');
    expect(options.map(option => option.getAttribute('aria-label'))).toEqual([
      expect.stringMatching(/^Manage trusted publishers\. Actions/),
      expect.stringMatching(/^Promote or revoke an artifact\. Actions/),
      expect.stringMatching(/^Repositories\. Pages/),
    ]);
    expect(options[0]).toBe(manage);
    expect(manage).toHaveAttribute('aria-selected', 'true');
    expect(input).toHaveAttribute('aria-activedescendant', manage.id);
  });

  it('keeps registry order when no title answers the query', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    // Empty query: the registry order, Overview first.
    const initial = screen.getAllByRole('option');
    expect(initial[0].getAttribute('aria-label')).toMatch(/^Overview\. Pages/);
    expect(initial[0]).toHaveAttribute('aria-selected', 'true');

    // A query only descriptions/keywords mention keeps it too.
    await user.type(input, 'atalog');
    await screen.findByRole('option', { name: /Artifacts\. Pages/ });
    const labels = screen
      .getAllByRole('option')
      .map(option => option.getAttribute('aria-label'));
    const repositoriesIndex = labels.findIndex(label =>
      label?.startsWith('Repositories. Pages')
    );
    const artifactsIndex = labels.findIndex(label =>
      label?.startsWith('Artifacts. Pages')
    );
    expect(repositoriesIndex).toBeGreaterThanOrEqual(0);
    expect(artifactsIndex).toBeGreaterThan(repositoriesIndex);
  });

  it('shows a refused administrative page blocked with its reason and never executes it', async () => {
    useAuthStore.setState({ administrativeCapability: 'denied' });
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'administration');
    const administration = await screen.findByRole('option', {
      name: /Blocked\. Requires administrator role/,
    });
    expect(administration).toHaveAttribute('aria-disabled', 'true');
    expect(administration).toHaveTextContent('Requires administrator role');

    await user.keyboard('{Enter}');
    expect(screen.getByTestId('palette-location')).toHaveTextContent('/');
    expect(screen.getByRole('dialog')).toBeInTheDocument();

    await user.click(administration);
    expect(screen.getByTestId('palette-location')).toHaveTextContent('/');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('shows a page the deployment does not declare blocked with its reason and never executes it', async () => {
    server.use(capabilitiesHandler(false));
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'tokens');
    const tokens = await screen.findByRole('option', {
      name: /API Tokens\. Pages/,
    });
    await waitFor(() =>
      expect(tokens).toHaveTextContent('Not available in this deployment')
    );
    expect(tokens).toHaveAttribute('aria-disabled', 'true');

    await user.keyboard('{Enter}');
    expect(screen.getByTestId('palette-location')).toHaveTextContent('/');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('finds repositories and artifacts by partial text and navigates to the artifact detail', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'libs');
    const repository = await screen.findByRole('option', {
      name: /libs\. Repositories/,
    });
    const artifact = await screen.findByRole('option', {
      name: /requests\. Artifacts/,
    });
    expect(repository).toBeInTheDocument();
    expect(artifact).toBeInTheDocument();

    await user.keyboard('{ArrowDown}');
    expect(input).toHaveAttribute('aria-activedescendant', artifact.id);

    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz'
      )
    );
  });

  it('navigates a repository result to the browser scoped to that repository', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'libs');
    const repository = await screen.findByRole('option', {
      name: /libs\. Repositories/,
    });
    await user.click(repository);

    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/browse?repository=libs'
      )
    );
  });

  it('shows user management blocked when this deployment does not declare it', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'User Management');
    const users = await screen.findByRole('option', {
      name: /User Management\. Pages.*Not available in this deployment/,
    });
    expect(users).toHaveAttribute('aria-disabled', 'true');

    await user.keyboard('{Enter}');
    expect(screen.getByTestId('palette-location')).toHaveTextContent('/');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('says so honestly when nothing matches, instead of failing', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPalette(user);

    await user.type(input, 'zzzznope');
    expect(
      await screen.findByText(/No results for “zzzznope”/)
    ).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('opens with Cmd-K (metaKey), focuses the search input and returns focus on Escape', async () => {
    const user = userEvent.setup();
    renderPalette();
    const before = screen.getByRole('button', { name: 'Focus before palette' });

    await user.click(before);
    const input = await openPaletteWithCmd(user);

    expect(input).toHaveFocus();
    expect(
      screen.getByRole('dialog', { name: 'Command palette' })
    ).toBeInTheDocument();

    await user.keyboard('{Escape}');
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    );
    await waitFor(() => expect(before).toHaveFocus());
  });

  it('opens with Cmd-K from inside an ordinary input, like Ctrl-K', async () => {
    const user = userEvent.setup();
    renderPalette();
    const field = screen.getByLabelText('Ordinary field');

    await user.click(field);
    const input = await openPaletteWithCmd(user);
    expect(input).toHaveFocus();
  });

  it('opens once when Ctrl and Cmd are both held', async () => {
    const user = userEvent.setup();
    renderPalette();

    await user.keyboard('{Control>}{Meta>}k{/Meta}{/Control}');

    const input = await screen.findByRole('combobox', {
      name: /Search pages, actions, repositories and artifacts/,
    });
    expect(input).toHaveFocus();
    expect(screen.getAllByRole('dialog')).toHaveLength(1);
    expect(
      screen.getAllByRole('combobox', {
        name: /Search pages, actions, repositories and artifacts/,
      })
    ).toHaveLength(1);
  });

  it('does not open on Meta with another key or on an Alt-modified K', async () => {
    const user = userEvent.setup();
    renderPalette();

    await user.keyboard('{Meta>}x{/Meta}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    await user.keyboard('{Control>}{Alt>}k{/Alt}{/Control}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    await user.keyboard('{Meta>}{Alt>}k{/Alt}{/Meta}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('does not open with Cmd-K on top of another modal that owns the screen', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter initialEntries={['/']}>
        <CommandPalette />
        <Modal open>
          <ModalContent>
            <ModalTitle>Ordinary modal</ModalTitle>
            <input aria-label="Modal field" />
          </ModalContent>
        </Modal>
      </MemoryRouter>
    );
    await screen.findByRole('dialog', { name: 'Ordinary modal' });

    await user.keyboard('{Meta>}k{/Meta}');

    expect(
      screen.queryByRole('combobox', { name: /Search pages/ })
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole('dialog', { name: 'Ordinary modal' })
    ).toBeInTheDocument();
  });

  it('carries the visible focus ring on the field itself, with and without results', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPaletteWithCmd(user);

    // The ring is on the field, from the shared focus token, and
    // inset so the full-bleed search bar cannot clip it. It does
    // not depend on there being an active option.
    expect(input.className).toContain('focus:ring-2');
    expect(input.className).toContain('focus:ring-inset');
    expect(input.className).toContain('focus:ring-[var(--hodei-focus-ring)]');
    expect(input.className).toContain('focus:outline-none');
    expect(input).toHaveFocus();
    expect(
      await screen.findByRole('option', { name: /Overview\. Pages/ })
    ).toBeInTheDocument();

    await user.type(input, 'zzzznope');
    expect(
      await screen.findByText(/No results for “zzzznope”/)
    ).toBeInTheDocument();
    expect(screen.queryByRole('option')).not.toBeInTheDocument();
    // Still focused, still ringed, with the list empty.
    expect(input).toHaveFocus();
    expect(input.className).toContain('focus:ring-[var(--hodei-focus-ring)]');
  });

  it('keeps DOM focus on the combobox while the arrows move the active option and Enter opens it', async () => {
    const user = userEvent.setup();
    renderPalette();
    const input = await openPaletteWithCmd(user);

    const overview = await screen.findByRole('option', {
      name: /Overview\. Pages/,
    });
    expect(input).toHaveAttribute('aria-activedescendant', overview.id);
    expect(input).toHaveFocus();

    await user.keyboard('{ArrowDown}');
    const repositories = await screen.findByRole('option', {
      name: /Repositories\. Pages/,
    });
    expect(input).toHaveFocus();
    expect(input).toHaveAttribute('aria-activedescendant', repositories.id);
    expect(repositories).toHaveAttribute('aria-selected', 'true');
    expect(overview).toHaveAttribute('aria-selected', 'false');

    await user.keyboard('{ArrowUp}');
    expect(input).toHaveFocus();
    expect(input).toHaveAttribute('aria-activedescendant', overview.id);
    expect(overview).toHaveAttribute('aria-selected', 'true');

    await user.keyboard('{ArrowDown}');
    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.getByTestId('palette-location')).toHaveTextContent(
        '/console/repositories'
      )
    );
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });
});
