/**
 * The screen for an address with no page, and the retired demo.
 *
 * An unknown address used to announce no main landmark at all and
 * offered only a back button over the browser history: from a
 * bookmark or a new tab there was nowhere to go. The retired demo,
 * mounted inside the authenticated layout, announced two mains. What
 * is measured here is the shared contract by role and accessible
 * name: exactly one main landmark, one level-1 heading naming the
 * state, a skip link that targets that main, and a continuation
 * reachable by keyboard alone, with and without an in-app previous
 * screen, for a signed-in and a signed-out session.
 */

import { act, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import {
  MemoryRouter,
  Route,
  Routes,
  useLocation,
  useRoutes,
} from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { NotFound } from '@/pages/NotFound';
import { routeConfig } from '@/router';
import { THEMES } from '@/shared/constants';
import { useAuthStore } from '@/shared/stores/auth.store';
import { useUIStore } from '@/shared/stores/ui.store';
import { render } from '@/shared/test/test-utils';
import type { User } from '@/shared/types';

vi.mock('@/pages/Dashboard', () => ({
  Dashboard: () => <div data-testid="overview-page">Overview Page</div>,
}));

vi.mock('@/pages/console/ConsoleRepositoriesPage', () => ({
  default: () => (
    <div data-testid="catalog-repositories-page">Catalog Repositories</div>
  ),
}));

vi.mock('@/pages/console/ConsoleBrowsePage', () => ({
  default: () => <div data-testid="catalog-browse-page">Catalog Browse</div>,
}));

const authenticatedUser: User = {
  id: 'principal-notfound-test',
  email: 'router@example.org',
  name: 'Router User',
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

const LocationProbe = () => {
  const location = useLocation();
  return (
    <div data-testid="current-location">
      {location.pathname}
      {location.search}
    </div>
  );
};

/** Tabs until the action with the given accessible name holds focus. */
const tabUntilFocused = async (
  user: ReturnType<typeof userEvent.setup>,
  name: string
) => {
  for (let attempt = 0; attempt < 12; attempt += 1) {
    await user.tab();
    const active = document.activeElement;
    if (
      active instanceof HTMLElement &&
      active.getAttribute('aria-label') === null &&
      active.textContent?.trim() === name
    ) {
      return active;
    }
    if (active instanceof HTMLElement && active.textContent?.trim() === name) {
      return active;
    }
  }
  throw new Error(`never focused: ${name}`);
};

const renderStandaloneNotFound = (initialEntries: string[]) =>
  render(
    <MemoryRouter initialEntries={initialEntries}>
      <Routes>
        <Route path="/" element={<h1>Overview destination</h1>} />
        <Route
          path="/console/browse"
          element={
            <>
              <h1>Browse destination</h1>
              <LocationProbe />
            </>
          }
        />
        <Route path="/login" element={<h1>Sign-in destination</h1>} />
        <Route path="*" element={<NotFound />} />
      </Routes>
    </MemoryRouter>
  );

const FullRoutes = () => {
  const element = useRoutes(routeConfig);
  return (
    <>
      {element}
      <LocationProbe />
    </>
  );
};

const renderFullRoute = (initialEntry: string) =>
  render(
    <MemoryRouter initialEntries={[initialEntry]}>
      <FullRoutes />
    </MemoryRouter>
  );

describe('the not-found screen on its own (direct address, no previous screen)', () => {
  beforeEach(() => {
    act(() => {
      useAuthStore.getState().login(authenticatedUser, 'token-notfound');
    });
  });

  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it('announces one main, one level-1 heading and a skip link onto that main', () => {
    renderStandaloneNotFound(['/definitely-not-a-route']);

    expect(screen.getAllByRole('main')).toHaveLength(1);
    expect(screen.getByRole('main')).toHaveAttribute('id', 'main-content');
    expect(screen.getByRole('main')).toHaveAttribute('tabindex', '-1');

    const headings = screen.getAllByRole('heading', { level: 1 });
    expect(headings).toHaveLength(1);
    expect(headings[0]).toHaveAccessibleName('Page not found');

    const skipLink = screen.getByRole('link', {
      name: 'Skip to main content',
    });
    expect(skipLink.getAttribute('href')).toContain('#main-content');
    expect(document.querySelector('#main-content')).toBe(
      screen.getByRole('main')
    );
  });

  it('offers no back control without a previous in-app screen, and continues by keyboard to the overview', async () => {
    const user = userEvent.setup();
    renderStandaloneNotFound(['/definitely-not-a-route']);

    expect(
      screen.queryByRole('button', { name: 'Go back' })
    ).not.toBeInTheDocument();

    const overview = await tabUntilFocused(user, 'Go to the overview');
    expect(overview).toHaveAttribute('href', '/');
    await user.keyboard('{Enter}');

    expect(
      await screen.findByRole('heading', {
        name: 'Overview destination',
        level: 1,
      })
    ).toBeInTheDocument();
  });

  it('also continues by keyboard to the artifact browser', async () => {
    const user = userEvent.setup();
    renderStandaloneNotFound(['/definitely-not-a-route']);

    const browse = await tabUntilFocused(user, 'Browse artifacts');
    expect(browse).toHaveAttribute('href', '/console/browse');
    await user.keyboard('{Enter}');

    expect(
      await screen.findByRole('heading', {
        name: 'Browse destination',
        level: 1,
      })
    ).toBeInTheDocument();
  });

  it('keeps one main and reachable continuation links under both themes', async () => {
    const user = userEvent.setup();
    for (const theme of [THEMES.LIGHT, THEMES.DARK]) {
      act(() => {
        useUIStore.getState().setTheme(theme);
      });
      const view = renderStandaloneNotFound(['/definitely-not-a-route']);

      expect(document.documentElement.classList.contains('dark')).toBe(
        theme === THEMES.DARK
      );
      expect(screen.getAllByRole('main')).toHaveLength(1);
      const overview = screen.getByRole('link', {
        name: 'Go to the overview',
      });
      const focused = await tabUntilFocused(user, 'Go to the overview');
      expect(focused).toBe(overview);
      view.unmount();
    }
  });
});

describe('the not-found screen after an in-app navigation', () => {
  beforeEach(() => {
    act(() => {
      useAuthStore.getState().login(authenticatedUser, 'token-notfound');
    });
  });

  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it('going back by keyboard returns to the previous screen with its query intact', async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter
        initialEntries={[
          '/console/browse?repository=libs&text=requests',
          '/definitely-not-a-route',
        ]}
        initialIndex={1}
      >
        <Routes>
          <Route
            path="/console/browse"
            element={
              <>
                <h1>Browse destination</h1>
                <LocationProbe />
              </>
            }
          />
          <Route path="*" element={<NotFound />} />
        </Routes>
      </MemoryRouter>
    );

    expect(screen.getAllByRole('main')).toHaveLength(1);
    const back = await tabUntilFocused(user, 'Go back');
    expect(back.tagName).toBe('BUTTON');
    await user.keyboard('{Enter}');

    expect(
      await screen.findByRole('heading', { name: 'Browse destination' })
    ).toBeInTheDocument();
    expect(screen.getByTestId('current-location')).toHaveTextContent(
      '/console/browse?repository=libs&text=requests'
    );
  });
});

describe('the not-found screen without a session', () => {
  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it('announces the same state and continues by keyboard to sign-in, never to a guarded screen', async () => {
    act(() => {
      useAuthStore.getState().logout();
    });
    const user = userEvent.setup();
    renderStandaloneNotFound(['/definitely-not-a-route']);

    expect(screen.getAllByRole('main')).toHaveLength(1);
    expect(
      screen.getByRole('heading', { name: 'Page not found', level: 1 })
    ).toBeInTheDocument();
    expect(
      screen.queryByRole('link', { name: 'Go to the overview' })
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: 'Go back' })
    ).not.toBeInTheDocument();

    const signIn = await tabUntilFocused(user, 'Go to sign in');
    expect(signIn).toHaveAttribute('href', '/login');
    await user.keyboard('{Enter}');

    expect(
      await screen.findByRole('heading', { name: 'Sign-in destination' })
    ).toBeInTheDocument();
  });
});

describe('one main landmark per document through the real routes', () => {
  beforeEach(() => {
    act(() => {
      useAuthStore.getState().login(authenticatedUser, 'token-notfound');
    });
  });

  afterEach(() => {
    act(() => {
      useAuthStore.getState().logout();
    });
  });

  it('an unknown address announces exactly one main with a reachable skip link', async () => {
    renderFullRoute('/definitely-not-a-route');

    expect(
      await screen.findByRole('heading', { name: 'Page not found', level: 1 })
    ).toBeInTheDocument();
    expect(screen.getAllByRole('main')).toHaveLength(1);
    expect(screen.getByRole('main')).toHaveAttribute('id', 'main-content');

    const skipLink = screen.getByRole('link', {
      name: 'Skip to main content',
    });
    expect(skipLink.getAttribute('href')).toContain('#main-content');
  });

  it('the retired demo announces exactly one main, from the layout, under one heading', async () => {
    renderFullRoute('/openapi-demo');

    expect(
      await screen.findByRole('heading', {
        name: 'OpenAPI demo unavailable',
        level: 1,
      })
    ).toBeInTheDocument();
    expect(screen.getAllByRole('main')).toHaveLength(1);
    expect(screen.getByRole('main')).toHaveAttribute('id', 'main-content');
    expect(screen.getAllByRole('heading', { level: 1 })).toHaveLength(1);
    expect(
      screen.getByRole('link', { name: 'Go to the overview' })
    ).toHaveAttribute('href', '/');
  });

  it.each(['/', '/console/browse', '/console/repositories'])(
    'the route %s keeps exactly one main',
    async path => {
      const view = renderFullRoute(path);
      expect(screen.getAllByRole('main')).toHaveLength(1);
      expect(screen.getByRole('main')).toHaveAttribute('id', 'main-content');
      view.unmount();
    }
  );
});
