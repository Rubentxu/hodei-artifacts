/**
 * The accessible skeleton every screen shares (HSP-530).
 *
 * The sign-in page used to be the only screen without landmarks or an
 * H1, the Dashboard jumped H1 -> H3 -> H2, and a failure notice shown
 * as the first content under a page title repeated the jump. What is
 * measured here is the shared contract instead: header + main on the
 * sign-in page, one H1 per screen, no skipped heading levels anywhere
 * on the linked screens (including their failure states), and a
 * distinguishable accessible name on every navigation landmark.
 */

import { http, HttpResponse } from 'msw';
import { screen } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { describe, expect, it } from 'vitest';

import { Header } from '@/components/layout/Header';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import Login from '@/pages/Login/Login';
import Dashboard from '@/pages/Dashboard/Dashboard';
import AdminPage from '@/pages/admin/AdminPage';
import UsersPage from '@/pages/admin/users/UsersPage';
import ProfilePage from '@/pages/profile/ProfilePage';
import TokensPage from '@/pages/settings/tokens/TokensPage';
import ConsoleAccountUsagePage from '@/pages/console/ConsoleAccountUsagePage';
import ConsoleBrowsePage from '@/pages/console/ConsoleBrowsePage';
import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import ConsoleRepositoriesPage from '@/pages/console/ConsoleRepositoriesPage';

const headingLevelsOf = (container: HTMLElement): number[] =>
  Array.from(container.querySelectorAll('h1, h2, h3, h4, h5, h6')).map(
    heading => Number(heading.tagName.charAt(1))
  );

/** One H1, and no level ever jumps down by more than one step. */
const expectLogicalOutline = (container: HTMLElement): number[] => {
  const levels = headingLevelsOf(container);
  expect(levels.filter(level => level === 1)).toHaveLength(1);
  levels.forEach((level, index) => {
    if (index > 0) {
      expect(level).toBeLessThanOrEqual(levels[index - 1] + 1);
    }
  });
  return levels;
};

/** The account usage answer the Dashboard summary renders. */
const usageAnswer = {
  account: 'real-account',
  stored_bytes: 2048,
  in_flight_bytes: 0,
  active_uploads: 2,
  limits: {
    max_stored_bytes_per_account: null,
    max_concurrent_uploads_per_account: null,
    retry_after_secs: 30,
  },
  accounting: {
    durable_storage: {
      authority: 'in-process',
      durable: false,
      stored_bytes: 2048,
      limit: null,
    },
    in_flight: { authority: 'in-process', durable: false, bytes: 0 },
    session_counters: {
      authority: 'in-process',
      durable: false,
      active_uploads: 2,
      note: 'the counters of this process: rate shaping, not accounting',
    },
  },
  note: 'this deployment has no durable quota authority',
};

const serveUsage = () =>
  server.use(
    http.get('/api/v1/account/usage', () => HttpResponse.json(usageAnswer))
  );

const refuseUsage = () =>
  server.use(
    http.get('/api/v1/account/usage', () =>
      HttpResponse.json({ message: 'unavailable' }, { status: 503 })
    )
  );

describe('the sign-in page skeleton', () => {
  it('opens with the same landmarks as the console: brand header, main and one H1', () => {
    const { container } = render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
      </MemoryRouter>
    );

    const banner = screen.getByRole('banner');
    expect(banner).toHaveTextContent('Hodei Artifacts');

    const main = screen.getByRole('main');
    expect(main).toHaveAttribute('id', 'main-content');

    const skipLink = screen.getByRole('link', {
      name: 'Skip to main content',
    });
    expect(skipLink.getAttribute('href')).toContain('#main-content');

    const topHeadings = screen.getAllByRole('heading', { level: 1 });
    expect(topHeadings).toHaveLength(1);
    expect(topHeadings[0]).toHaveTextContent('Sign in to Hodei Artifacts');
    expectLogicalOutline(container);
  });
});

describe('heading order on the linked screens', () => {
  it('keeps the Dashboard outline logical when the usage summary answers', async () => {
    serveUsage();
    const { container } = render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );

    const summary = await screen.findByRole('heading', {
      name: 'Account Usage & Quotas',
    });
    expect(summary.tagName).toBe('H2');
    expectLogicalOutline(container);
  });

  it('keeps the Dashboard outline logical when the usage summary fails', async () => {
    refuseUsage();
    const { container } = render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expectLogicalOutline(container);
  });

  it('keeps the account usage page logical when the service fails', async () => {
    refuseUsage();
    const { container } = render(
      <MemoryRouter>
        <ConsoleAccountUsagePage />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expectLogicalOutline(container);
  });

  it('keeps the repositories page logical when the service fails', async () => {
    server.use(
      http.get('/api/v1/catalog/repositories', () =>
        HttpResponse.json({ message: 'unavailable' }, { status: 503 })
      )
    );
    const { container } = render(
      <MemoryRouter>
        <ConsoleRepositoriesPage />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expectLogicalOutline(container);
  });

  it('keeps the browse page logical when the search fails', async () => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [{ name: 'npm', modes: ['hosted', 'proxy', 'group'] }],
        })
      ),
      http.get('/api/v1/search', () =>
        HttpResponse.json({ message: 'unavailable' }, { status: 503 })
      )
    );
    const { container } = render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <ConsoleBrowsePage />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expectLogicalOutline(container);
  });

  it('keeps the package detail page logical when the detail fails', async () => {
    server.use(
      http.get('/api/v1/packages/:repository/*', () =>
        HttpResponse.json({ message: 'unavailable' }, { status: 503 })
      )
    );
    const { container } = render(
      <MemoryRouter
        initialEntries={['/console/packages/libs/requests/2.32.3/pkg.tgz']}
      >
        <Routes>
          <Route
            path="/console/packages/:repository/*"
            element={<ConsolePackagePage />}
          />
        </Routes>
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expectLogicalOutline(container);
  });

  it.each([
    ['the administration hub', <AdminPage />],
    ['the users page', <UsersPage />],
    ['the tokens page', <TokensPage />],
    ['the profile page', <ProfilePage />],
  ])('keeps %s logical', (_label, page) => {
    const { container } = render(<MemoryRouter>{page}</MemoryRouter>);
    expectLogicalOutline(container);
  });
});

describe('navigation landmark names', () => {
  it('gives every navigation landmark on the Dashboard a distinct name', async () => {
    serveUsage();
    const { container } = render(
      <MemoryRouter>
        <Header />
        <Dashboard />
      </MemoryRouter>
    );

    expect(await screen.findByText('real-account')).toBeInTheDocument();

    const labels = Array.from(container.querySelectorAll('nav')).map(nav =>
      nav.getAttribute('aria-label')
    );
    expect(labels.length).toBeGreaterThan(1);
    expect(labels.every(label => label !== null && label !== '')).toBe(true);
    expect(new Set(labels).size).toBe(labels.length);
    expect(labels).toContain('Primary navigation');
    expect(labels).toContain('Access management');
    expect(labels).toContain('Registry navigation');
  });
});
