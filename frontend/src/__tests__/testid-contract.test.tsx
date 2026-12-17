/**
 * The stable `data-testid` contract of the main console screens (HSP-546).
 *
 * The audit of 2026-12-17 measured the screens with zero testids: only
 * Activity and the command palette were instrumented, so e2e tests and
 * agents had to locate regions and actions by visible text or by class.
 * This contract declares, per view, the testids an e2e or an agent needs
 * to locate the key regions and actions without depending on text, and
 * fails when a view loses one of them — in the source, and in the DOM
 * for the screens rendered here.
 *
 * Naming follows the existing pattern of `ActivityTimelineView`: stable
 * kebab-case ids built from the region or action, never from visible
 * text. Repeated items of a list share one static id (as `activity-
 * entry` does), except where the contract names the row by its index
 * (browse results, repositories cards are scoped by their container,
 * administration destinations, access policies) or by its stable key
 * (tabs, navigation areas).
 *
 * Adding a testid to a view without declaring it here is allowed; this
 * contract is the floor, not the ceiling. Removing a declared one is
 * not: update the contract in the same change, on purpose.
 */
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { http, HttpResponse } from 'msw';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, describe, expect, it } from 'vitest';

import { Header } from '@/components/layout/Header';
import { render, screen } from '@/shared/test/test-utils';
import { server } from '@/shared/test/mocks/server';
import { useAuthStore } from '@/shared/stores/auth.store';
import { useUIStore } from '@/shared/stores/ui.store';

import Dashboard from '../pages/Dashboard/Dashboard';
import Login from '../pages/Login/Login';

interface DeclaredView {
  view: string;
  /** Source file that owns the testids, relative to `src/`. */
  file: string;
  /** Static testids, plus dynamic prefixes written with a trailing dash. */
  ids: readonly string[];
}

const TESTID_CONTRACT: readonly DeclaredView[] = [
  {
    view: 'Login',
    file: 'pages/Login/Login.tsx',
    ids: ['login-form', 'login-token-input', 'login-submit'],
  },
  {
    view: 'Dashboard',
    file: 'pages/Dashboard/Dashboard.tsx',
    ids: [
      'dashboard-access-card',
      'dashboard-access-policies-link',
      'dashboard-explore-card',
      'dashboard-repositories-link',
      'dashboard-browse-link',
      'dashboard-activity-link',
    ],
  },
  {
    view: 'Dashboard account usage summary',
    file: 'features/console/components/AccountUsageSummary.tsx',
    ids: [
      'dashboard-usage-card',
      'dashboard-usage-account-value',
      'dashboard-usage-stored-value',
      'dashboard-usage-active-uploads-value',
      'dashboard-usage-details-link',
    ],
  },
  {
    view: 'Repositories',
    file: 'features/console/components/RepositoriesView.tsx',
    ids: [
      'repositories-tablist',
      'repositories-tab-',
      'repositories-panel-repositories',
      'repositories-panel-capabilities',
      'repository-create-button',
      'repository-list',
      'repository-list-empty',
      'repository-card',
      'repository-browse-link',
      'repository-connect-client',
    ],
  },
  {
    view: 'Repository management',
    file: 'features/console/components/RepositoryManageSection.tsx',
    ids: [
      'repository-manage-toggle',
      'repository-manage-panel',
      'repository-manage-tags-section',
      'repository-manage-tags-input',
      'repository-manage-save-tags',
      'repository-manage-tags-permission-reason',
      'repository-manage-admission-permission-reason',
      'repository-manage-freeze-permission-reason',
      'repository-manage-admission-section',
      'repository-manage-admission-integrity',
      'repository-manage-admission-scan',
      'repository-manage-admission-policy-version',
      'repository-manage-admission-provider-url',
      'repository-manage-admission-provider-id',
      'repository-manage-admission-provider-version',
      'repository-manage-save-admission',
      'repository-manage-remove-admission',
      'repository-manage-freeze-section',
      'repository-manage-freeze-scope',
      'repository-manage-freeze-reason',
      'repository-manage-freeze-until',
      'repository-manage-freeze-button',
      'repository-manage-release-freeze-button',
      'repository-manage-other-settings-section',
      'repository-manage-publishers-section',
      'repository-publisher-item',
      'repository-publisher-remove',
      'repository-publisher-id-input',
      'repository-publisher-issuer-input',
      'repository-publisher-audience-input',
      'repository-publisher-jwks-url-input',
      'repository-publisher-subject-input',
      'repository-publisher-claims-input',
      'repository-publisher-register-button',
    ],
  },
  {
    view: 'Browse',
    file: 'features/console/components/BrowseView.tsx',
    ids: [
      'browse-filters-form',
      'browse-filter-repository',
      'browse-filter-package',
      'browse-filter-version',
      'browse-filter-text',
      'browse-filter-format',
      'browse-filter-digest',
      'browse-filter-tag',
      'browse-reset-button',
      'browse-search-button',
      'browse-results-list',
      'browse-result-',
      'browse-results-summary',
      'browse-pagination',
      'browse-pagination-previous',
      'browse-pagination-next',
      'browse-pagination-page-label',
    ],
  },
  {
    view: 'Package detail',
    file: 'features/console/components/PackageDetailView.tsx',
    ids: [
      'package-detail',
      'package-detail-name',
      'package-detail-location',
      'package-detail-trust-badge',
      'package-detail-download',
      'package-detail-activity-link',
      'package-detail-promote',
      'package-detail-promote-reason',
      'package-detail-revoke',
      'package-detail-identity-card',
      'package-detail-copy-digest',
      'package-detail-copy-reference',
      'package-detail-copy-link',
      'package-detail-tablist',
      'package-detail-tab-',
      'package-detail-panel-',
      'package-detail-digest-mismatch',
    ],
  },
  {
    view: 'Administration',
    file: 'pages/admin/AdminPage.tsx',
    ids: ['admin-page', 'admin-destinations', 'admin-destination-'],
  },
  {
    view: 'Access Policies',
    file: 'pages/settings/policies/PoliciesPage.tsx',
    ids: [
      'access-policies-page',
      'access-policies-list',
      'access-policy-item-',
      'access-policy-edit-',
      'access-policy-delete-',
      'access-policy-form',
      'access-policy-id-input',
      'access-policy-content-input',
      'access-policy-description-input',
      'access-policy-principals-input',
      'access-policy-submit',
      'access-policy-cancel',
    ],
  },
  {
    view: 'Header',
    file: 'components/layout/Header/Header.tsx',
    ids: [
      'app-header',
      'header-home-link',
      'header-nav-desktop',
      'header-nav-',
      'header-theme-toggle-desktop',
      'header-theme-toggle-mobile',
      'header-logout',
      'header-mobile-menu-toggle',
      'header-nav-mobile',
      'header-nav-mobile-',
      'header-logout-mobile',
    ],
  },
];

/**
 * The source of a view file, read from the same tree the suite runs.
 *
 * Resolved from the working directory (`npm test` runs in `frontend/`;
 * from the repository root the tree is under `frontend/src/`).
 */
const sourceOf = (relativeFile: string): string => {
  const candidates = [
    resolve(process.cwd(), 'src', relativeFile),
    resolve(process.cwd(), 'frontend', 'src', relativeFile),
  ];
  const found = candidates.find(candidate => existsSync(candidate));
  if (!found) {
    throw new Error(
      `View source not found for ${relativeFile}; looked in: ${candidates.join(', ')}`
    );
  }
  return readFileSync(join(found), 'utf8');
};

describe('data-testid contract (HSP-546)', () => {
  for (const { view, file, ids } of TESTID_CONTRACT) {
    it(`${view} declares its key testids in ${file}`, () => {
      const source = sourceOf(file);
      for (const id of ids) {
        // A trailing dash declares a dynamic template (`browse-result-${index}`):
        // the literal is a template literal, not a quoted string.
        const needle = id.endsWith('-')
          ? `data-testid={\`${id}`
          : `data-testid="${id}"`;
        expect(source, `${file} must declare ${needle}`).toContain(needle);
      }
    });
  }

  it('login exposes the token field and the submit by testid', () => {
    render(
      <MemoryRouter initialEntries={['/login']}>
        <Login />
      </MemoryRouter>
    );

    expect(screen.getByTestId('login-form')).toBeInTheDocument();
    expect(screen.getByTestId('login-token-input')).toBeInTheDocument();
    expect(screen.getByTestId('login-submit')).toBeInTheDocument();
  });

  it('dashboard exposes the usage card, its values and the access and explore cards', async () => {
    server.use(
      http.get('/api/v1/account/usage', () =>
        HttpResponse.json({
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
            in_flight: {
              authority: 'in-process',
              durable: false,
              bytes: 0,
            },
            session_counters: {
              authority: 'in-process',
              durable: false,
              active_uploads: 2,
              note: 'the counters of this process: rate shaping, not accounting',
            },
          },
          note: 'this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book',
        })
      )
    );
    render(
      <MemoryRouter>
        <Dashboard />
      </MemoryRouter>
    );

    expect(
      await screen.findByTestId('dashboard-usage-card')
    ).toBeInTheDocument();
    expect(
      await screen.findByTestId('dashboard-usage-account-value')
    ).toHaveTextContent('real-account');
    expect(
      screen.getByTestId('dashboard-usage-stored-value')
    ).toBeInTheDocument();
    expect(
      screen.getByTestId('dashboard-usage-active-uploads-value')
    ).toBeInTheDocument();
    expect(screen.getByTestId('dashboard-usage-details-link')).toHaveAttribute(
      'href',
      '/console/usage'
    );
    expect(screen.getByTestId('dashboard-access-card')).toBeInTheDocument();
    expect(
      screen.getByTestId('dashboard-access-policies-link')
    ).toHaveAttribute('href', '/settings/policies');
    expect(screen.getByTestId('dashboard-explore-card')).toBeInTheDocument();
    expect(screen.getByTestId('dashboard-repositories-link')).toHaveAttribute(
      'href',
      '/console/repositories'
    );
    expect(screen.getByTestId('dashboard-browse-link')).toHaveAttribute(
      'href',
      '/console/browse'
    );
    expect(screen.getByTestId('dashboard-activity-link')).toHaveAttribute(
      'href',
      '/console/activity'
    );
  });

  it('header exposes desktop and mobile navigation, theme toggles and logout by testid', () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={['/']}>
          <Header />
        </MemoryRouter>
      </QueryClientProvider>
    );

    expect(screen.getByTestId('app-header')).toBeInTheDocument();
    expect(screen.getByTestId('header-home-link')).toHaveAttribute('href', '/');
    const desktopNav = screen.getByTestId('header-nav-desktop');
    expect(desktopNav).toBeInTheDocument();
    for (const area of [
      'overview',
      'repositories',
      'artifacts',
      'administration',
    ]) {
      expect(screen.getByTestId(`header-nav-${area}`)).toBeInTheDocument();
    }
    expect(
      screen.getByTestId('header-theme-toggle-desktop')
    ).toBeInTheDocument();
    expect(
      screen.getByTestId('header-theme-toggle-mobile')
    ).toBeInTheDocument();
    expect(screen.getByTestId('header-logout')).toBeInTheDocument();
    expect(screen.getByTestId('header-mobile-menu-toggle')).toBeInTheDocument();
    expect(screen.getByTestId('header-nav-mobile')).toBeInTheDocument();
    expect(
      screen.getByTestId('header-nav-mobile-overview')
    ).toBeInTheDocument();
    expect(screen.getByTestId('header-logout-mobile')).toBeInTheDocument();
  });
});

beforeEach(() => {
  useAuthStore.getState().logout();
  useUIStore.getState().clearNotifications();
});
