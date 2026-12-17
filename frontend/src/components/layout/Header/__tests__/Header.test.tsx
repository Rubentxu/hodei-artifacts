import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { fireEvent, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { http, HttpResponse } from 'msw';
import { renderWithProviders } from '@/shared/test/test-utils';
import { server } from '@/shared/test/mocks/server';
import { AccountUsageSummary } from '@/features/console/components/AccountUsageSummary';
import { Header } from '@/components/layout/Header';
import { useUIStore } from '@/shared/stores/ui.store';
import { THEMES } from '@/shared/constants';

function renderHeader(initialEntry = '/', basename = '/') {
  // The header reads the deployment capabilities to decide which
  // user links it offers, so it renders under a query client like
  // in the application.
  const testQueryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={testQueryClient}>
      <MemoryRouter basename={basename} initialEntries={[initialEntry]}>
        <Header />
      </MemoryRouter>
    </QueryClientProvider>
  );
}

const originalShowModal = HTMLDialogElement.prototype.showModal;
const originalClose = HTMLDialogElement.prototype.close;

beforeEach(() => {
  Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
    configurable: true,
    value: function (this: HTMLDialogElement) {
      this.setAttribute('open', '');
    },
  });
  Object.defineProperty(HTMLDialogElement.prototype, 'close', {
    configurable: true,
    value: function (this: HTMLDialogElement) {
      this.removeAttribute('open');
      this.dispatchEvent(new Event('close'));
    },
  });
  document.documentElement.classList.remove('dark');
  useUIStore.getState().setTheme(THEMES.LIGHT);
});

afterEach(() => {
  if (originalShowModal) {
    Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
      configurable: true,
      value: originalShowModal,
    });
  } else {
    Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal');
  }
  if (originalClose) {
    Object.defineProperty(HTMLDialogElement.prototype, 'close', {
      configurable: true,
      value: originalClose,
    });
  } else {
    Reflect.deleteProperty(HTMLDialogElement.prototype, 'close');
  }
});

describe('Header canonical navigation', () => {
  it('renders a single visible entry for each of the 4 canonical areas', () => {
    renderHeader('/');

    const primaryNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    const links = within(primaryNav).getAllByRole('link');

    expect(links).toHaveLength(4);
    expect(links.map(link => link.textContent)).toEqual([
      'Overview',
      'Repositories',
      'Artifacts',
      'Administration',
    ]);
    expect(links.map(link => link.getAttribute('href'))).toEqual([
      '/',
      '/console/repositories',
      '/console/browse',
      '/admin',
    ]);
  });

  it('offers no Profile or API Tokens link when the deployment does not declare them', async () => {
    // The shared capabilities answer declares neither feature.
    renderHeader('/');
    const primaryNav = await screen.findByRole('navigation', {
      name: 'Primary navigation',
    });
    expect(within(primaryNav).getAllByRole('link')).toHaveLength(4);
    expect(
      screen.queryByRole('link', { name: 'Profile' })
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole('link', { name: 'API Tokens' })
    ).not.toBeInTheDocument();
  });

  it('links Profile and API Tokens from the user area when the deployment declares them', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [],
          declared_formats: [],
          profiles: [],
          deployment: {
            token_management: { available: true },
            profile_management: { available: true },
          },
          actions: [],
        })
      )
    );
    renderHeader('/');

    const profileLinks = await screen.findAllByRole('link', {
      name: 'Profile',
    });
    expect(profileLinks.length).toBeGreaterThan(0);
    expect(profileLinks[0]).toHaveAttribute('href', '/profile');
    const tokenLinks = screen.getAllByRole('link', { name: 'API Tokens' });
    expect(tokenLinks.length).toBeGreaterThan(0);
    expect(tokenLinks[0]).toHaveAttribute('href', '/settings/tokens');
  });

  it('marks Catalog Repositories as Repositories and the retired registry path as no area', () => {
    const { unmount } = renderHeader('/console/repositories');
    const catalogNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    expect(
      within(catalogNav).getByRole('link', { name: 'Repositories' })
    ).toHaveAttribute('aria-current', 'page');
    expect(
      within(catalogNav).getByRole('link', { name: 'Administration' })
    ).not.toHaveAttribute('aria-current');
    unmount();

    renderHeader('/repositories');
    const registryNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    expect(
      within(registryNav).queryByRole('link', { current: 'page' })
    ).not.toBeInTheDocument();
    expect(
      within(registryNav).getByRole('link', { name: 'Administration' })
    ).not.toHaveAttribute('aria-current');
    expect(
      within(registryNav).getByRole('link', { name: 'Repositories' })
    ).not.toHaveAttribute('aria-current');
  });

  it('highlights Artifacts for package detail routes', () => {
    renderHeader('/console/packages/npm-local/scope/pkg');
    const primaryNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    expect(
      within(primaryNav).getByRole('link', { name: 'Artifacts' })
    ).toHaveAttribute('aria-current', 'page');
  });

  describe.each(['/', '/portal/tools'])('with basename %s', basename => {
    const prefix = basename === '/' ? '' : basename;

    it('keeps only Overview current after following View details to account usage', async () => {
      const user = userEvent.setup();
      server.use(
        http.get('/api/v1/account/usage', () =>
          HttpResponse.json({ message: 'unavailable' }, { status: 503 })
        )
      );
      renderWithProviders(
        <MemoryRouter basename={basename} initialEntries={[`${prefix}/`]}>
          <Header />
          <Routes>
            <Route path="/" element={<AccountUsageSummary />} />
            <Route path="/console/usage" element={null} />
          </Routes>
        </MemoryRouter>
      );
      const primaryNav = screen.getByRole('navigation', {
        name: 'Primary navigation',
      });
      expect(
        within(primaryNav).getByRole('link', { current: 'page' })
      ).toHaveTextContent('Overview');
      const detailsLink = screen.getByRole('link', { name: 'View details' });
      expect(detailsLink).toHaveAttribute('href', `${prefix}/console/usage`);

      await user.click(detailsLink);

      expect(
        screen.queryByRole('link', { name: 'View details' })
      ).not.toBeInTheDocument();
      expect(
        within(primaryNav).getByRole('link', { current: 'page' })
      ).toHaveTextContent('Overview');
    });

    it.each(['desktop', 'mobile'])(
      'marks only Overview on direct account usage entry in %s navigation',
      async navigation => {
        const user = userEvent.setup();
        renderHeader(`${prefix}/console/usage`, basename);
        if (navigation === 'mobile') {
          await user.click(
            screen.getByRole('button', { name: 'Open navigation menu' })
          );
        }
        const nav = screen.getByRole('navigation', {
          name:
            navigation === 'mobile'
              ? 'Mobile primary navigation'
              : 'Primary navigation',
        });
        expect(
          within(nav).getByRole('link', { current: 'page' })
        ).toHaveTextContent('Overview');
        expect(
          within(nav)
            .getAllByRole('link')
            .map(link => link.getAttribute('href'))
        ).toEqual([
          basename,
          `${prefix}/console/repositories`,
          `${prefix}/console/browse`,
          `${prefix}/admin`,
        ]);
      }
    );
  });

  it.each([
    ['/', 'Overview'],
    ['/dashboard', 'Overview'],
    ['/overview', 'Overview'],
    ['/console/repositories', 'Repositories'],
    ['/console/repositories/npm-local', 'Repositories'],
    ['/console/browse', 'Artifacts'],
    ['/console/packages/npm-local/scope/pkg', 'Artifacts'],
    ['/artifacts', 'Artifacts'],
    ['/search', 'Artifacts'],
    ['/admin', 'Administration'],
    ['/settings', 'Administration'],
    ['/console/policy-studio', 'Administration'],
    ['/policies', 'Administration'],
    ['/openapi-demo', 'Administration'],
  ])('keeps %s in only the %s area', (path, area) => {
    renderHeader(path);
    const primaryNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    expect(
      within(primaryNav).getByRole('link', { current: 'page' })
    ).toHaveTextContent(area);
  });

  it.each(['/unknown', '/console/usage-other', '/console/usage/unknown'])(
    'does not select a primary area for unknown route %s',
    path => {
      renderHeader(path);
      const primaryNav = screen.getByRole('navigation', {
        name: 'Primary navigation',
      });
      expect(
        within(primaryNav).queryByRole('link', { current: 'page' })
      ).not.toBeInTheDocument();
    }
  );

  it('opens the mobile dialog on the first navigation link and restores focus on cancel', async () => {
    const user = userEvent.setup();
    renderHeader('/');

    const primaryNav = screen.getByRole('navigation', {
      name: 'Primary navigation',
    });
    for (const link of within(primaryNav).getAllByRole('link')) {
      expect(link.className).toContain('focus-visible:ring-2');
    }

    const toggleButton = screen.getByRole('button', {
      name: 'Open navigation menu',
    });
    expect(toggleButton).toHaveAttribute('aria-expanded', 'false');

    await user.click(toggleButton);

    expect(toggleButton).toHaveAttribute('aria-expanded', 'true');
    const dialog = screen.getByRole('dialog', {
      name: 'Mobile navigation menu',
    });
    const mobileNav = within(dialog).getByRole('navigation', {
      name: 'Mobile primary navigation',
    });
    const links = within(mobileNav).getAllByRole('link');
    expect(links.map(link => link.textContent)).toEqual([
      'Overview',
      'Repositories',
      'Artifacts',
      'Administration',
    ]);
    expect(links[0]).toHaveFocus();

    await user.tab();
    expect(links[1]).toHaveFocus();

    fireEvent(dialog, new Event('cancel', { cancelable: true }));
    expect(
      screen.queryByRole('navigation', { name: 'Mobile primary navigation' })
    ).not.toBeInTheDocument();
    expect(toggleButton).toHaveFocus();
    // Closing re-applies the collapsed concealment: the dialog subtree
    // is inert again and only the primary navigation exposes its links.
    expect(dialog).toHaveAttribute('inert');
    expect(screen.getAllByRole('link', { name: 'Overview' })).toHaveLength(1);
  });

  it('keeps the collapsed mobile navigation out of the accessibility tree and tab order', async () => {
    const user = userEvent.setup();
    const { container } = renderHeader('/');

    const toggleButton = screen.getByRole('button', {
      name: 'Open navigation menu',
    });
    expect(toggleButton).toHaveAttribute('aria-expanded', 'false');

    const dialog = container.querySelector('#mobile-primary-nav');
    expect(dialog).not.toBeNull();
    expect(dialog).toHaveAttribute('inert');

    // One exposed navigation landmark, and no duplicate mobile links:
    // the collapsed drawer must not compete with the primary nav.
    expect(
      screen.queryByRole('navigation', { name: 'Mobile primary navigation' })
    ).toBeNull();
    const landmarks = screen.getAllByRole('navigation');
    expect(landmarks).toHaveLength(1);
    expect(landmarks[0]).toHaveAttribute('aria-label', 'Primary navigation');
    expect(screen.getAllByRole('link', { name: 'Overview' })).toHaveLength(1);
    expect(
      screen.getAllByRole('link', { name: 'Administration' })
    ).toHaveLength(1);

    // Tabbing through the header never lands inside the collapsed drawer.
    for (let step = 0; step < 10; step++) {
      await user.tab();
      expect(dialog?.contains(document.activeElement)).not.toBe(true);
    }
  });

  it('removes inert while the mobile menu is open and reapplies it when the toggle closes it', async () => {
    const user = userEvent.setup();
    const { container } = renderHeader('/');
    const dialog = container.querySelector('#mobile-primary-nav');
    expect(dialog).toHaveAttribute('inert');

    const toggleButton = screen.getByRole('button', {
      name: 'Open navigation menu',
    });
    await user.click(toggleButton);

    expect(toggleButton).toHaveAttribute('aria-expanded', 'true');
    expect(dialog).not.toHaveAttribute('inert');
    const mobileNav = screen.getByRole('navigation', {
      name: 'Mobile primary navigation',
    });
    const mobileLinks = within(mobileNav).getAllByRole('link');
    expect(mobileLinks[0]).toHaveFocus();
    await user.tab();
    expect(mobileLinks[1]).toHaveFocus();

    await user.click(
      screen.getByRole('button', { name: 'Close navigation menu' })
    );

    expect(toggleButton).toHaveAttribute('aria-expanded', 'false');
    expect(dialog).toHaveAttribute('inert');
    expect(
      screen.queryByRole('navigation', { name: 'Mobile primary navigation' })
    ).toBeNull();
    expect(screen.getAllByRole('link', { name: 'Overview' })).toHaveLength(1);
    expect(toggleButton).toHaveFocus();
  });

  it('toggles light and dark theme classes on the document root', async () => {
    const user = userEvent.setup();
    renderHeader('/');

    const themeButtons = screen.getAllByRole('button', {
      name: 'Switch to dark theme',
    });
    await user.click(themeButtons[0]);

    expect(document.documentElement.classList.contains('dark')).toBe(true);
    expect(
      screen.getAllByRole('button', { name: 'Switch to light theme' }).length
    ).toBeGreaterThan(0);
  });

  it.each([320, 375, 768, 1280])(
    'keeps the full header off the compact layout at %spx and Logout reachable',
    async width => {
      Object.defineProperty(window, 'innerWidth', {
        configurable: true,
        value: width,
      });
      window.dispatchEvent(new Event('resize'));
      renderHeader('/');

      // Below the large breakpoint the compact menu owns the
      // navigation, so the authenticated desktop row (brand, nav,
      // welcome, Logout) never has to fit a tablet width; from the
      // large breakpoint up it is the compact row that steps aside.
      expect(screen.getByTestId('header-nav-desktop').className).toContain(
        'lg:flex'
      );
      expect(
        screen.getByTestId('header-mobile-menu-toggle').parentElement?.className
      ).toContain('lg:hidden');
      expect(
        document.getElementById('mobile-primary-nav')?.className
      ).toContain('lg:hidden');

      const logout = screen.getByTestId('header-logout');
      expect(logout).not.toBeDisabled();
      logout.focus();
      expect(logout).toHaveFocus();
      // The navigation tabs stay reachable by keyboard too.
      const nav = screen.getByTestId('header-nav-desktop');
      const firstTab = within(nav).getAllByRole('link')[0] as HTMLElement;
      firstTab.focus();
      expect(firstTab).toHaveFocus();
    }
  );
});
