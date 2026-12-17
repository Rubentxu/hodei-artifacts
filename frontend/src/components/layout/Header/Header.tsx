import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { Menu, Moon, Sun, X } from 'lucide-react';
import { useAuth } from '@/shared/stores/auth.store';
import { useTheme } from '@/shared/stores/ui.store';
import { THEMES } from '@/shared/constants';
import { Button } from '@/components/ui/Button';
import { useDeploymentFeature } from '@/features/console/hooks/useConsole';
import { actionById, routeOf } from '@/features/console/lib/actionRegistry';
import { CANONICAL_NAV_ITEMS, isNavItemActive } from './navigation';

// The Profile and API Tokens links are registry entries
// (`page.profile`, `page.apiTokens`): their titles and routes are
// read from the single registry, never restated here. Whether the
// entry is offered at all stays governed by the deployment
// declaration below, exactly as before.
const profileAction = actionById('page.profile');
const tokensAction = actionById('page.apiTokens');

const FOCUS_RING_CLASS =
  'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--hodei-surface)]';

const Header = () => {
  const { user, logout } = useAuth();
  const { theme, setTheme } = useTheme();
  const location = useLocation();
  const navigate = useNavigate();
  const [mobileMenuOpen, setMobileMenuOpen] = useState(false);
  const menuButtonRef = useRef<HTMLButtonElement>(null);
  const mobileMenuDialogRef = useRef<HTMLDialogElement>(null);
  // User surfaces exist only where the deployment declares them:
  // links to pages this deployment does not offer are not shown,
  // and while the declaration is unknown no new link appears.
  const profileOffered =
    useDeploymentFeature('profileManagement') === 'available';
  const tokensOffered = useDeploymentFeature('tokenManagement') === 'available';

  const isDark =
    theme === THEMES.DARK ||
    (theme === THEMES.SYSTEM &&
      typeof window !== 'undefined' &&
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(prefers-color-scheme: dark)').matches);

  const handleToggleTheme = () => {
    setTheme(isDark ? THEMES.LIGHT : THEMES.DARK);
  };

  const handleLogout = () => {
    logout();
    setMobileMenuOpen(false);
    navigate('/login');
  };

  // Close the mobile navigation drawer when the route changes.
  useEffect(() => {
    setMobileMenuOpen(false);
  }, [location.pathname]);

  // Use the browser's modal-dialog behavior for inertness and tab containment.
  // A layout effect, not a passive one: closing flips the drawer inert
  // (below) while its first link may still hold focus, so the dialog must
  // close and return focus before anything paints in between.
  useLayoutEffect(() => {
    const dialog = mobileMenuDialogRef.current;
    if (!dialog) {
      return;
    }

    if (mobileMenuOpen && !dialog.open) {
      dialog.showModal();
      dialog.querySelector<HTMLElement>('a[href]')?.focus();
    } else if (!mobileMenuOpen && dialog.open) {
      dialog.close();
    }
  }, [mobileMenuOpen]);

  const navLinkClass = (active: boolean) =>
    [
      'rounded-md px-3 py-2 text-sm font-medium transition-colors',
      FOCUS_RING_CLASS,
      active
        ? 'bg-[var(--hodei-action)] text-[var(--hodei-action-foreground)] shadow-xs'
        : 'text-[var(--hodei-text-muted)] hover:bg-[var(--hodei-surface-muted)] hover:text-[var(--hodei-text)]',
    ].join(' ');

  return (
    <header
      className="border-b border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] shadow-xs"
      data-testid="app-header"
    >
      <div className="container mx-auto px-4 py-3 sm:px-6">
        <div className="flex min-w-0 items-center justify-between gap-4">
          <div className="flex min-w-0 items-center gap-6">
            <Link
              to="/"
              data-testid="header-home-link"
              className={`flex items-center gap-2 rounded-md px-1.5 py-1 text-lg font-bold tracking-tight text-[var(--hodei-text)] ${FOCUS_RING_CLASS}`}
            >
              <span
                className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-[var(--hodei-slate)] text-xs font-semibold text-white"
                aria-hidden="true"
              >
                HA
              </span>
              <span>Hodei Artifacts</span>
            </Link>

            <nav
              aria-label="Primary navigation"
              className="hidden lg:flex items-center gap-1"
              data-testid="header-nav-desktop"
            >
              {CANONICAL_NAV_ITEMS.map(item => {
                const active = isNavItemActive(location.pathname, item.id);
                return (
                  <Link
                    key={item.id}
                    to={item.to}
                    aria-current={active ? 'page' : undefined}
                    className={navLinkClass(active)}
                    data-testid={`header-nav-${item.id}`}
                  >
                    {item.label}
                  </Link>
                );
              })}
            </nav>
          </div>

          <div className="hidden min-w-0 items-center gap-3 lg:flex">
            <button
              type="button"
              data-testid="header-theme-toggle-desktop"
              onClick={handleToggleTheme}
              aria-label={
                isDark ? 'Switch to light theme' : 'Switch to dark theme'
              }
              className={`inline-flex h-9 w-9 items-center justify-center rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text-muted)] hover:bg-[var(--hodei-surface-muted)] hover:text-[var(--hodei-text)] ${FOCUS_RING_CLASS}`}
            >
              {isDark ? (
                <Sun className="h-4 w-4" aria-hidden="true" />
              ) : (
                <Moon className="h-4 w-4" aria-hidden="true" />
              )}
            </button>
            <span
              className="min-w-0 truncate text-sm text-[var(--hodei-text-muted)]"
              title={user?.name ?? 'User'}
            >
              Welcome, {user?.name ?? 'User'}
            </span>
            {profileOffered && profileAction && routeOf(profileAction) && (
              <Link
                to={routeOf(profileAction)!}
                aria-current={
                  location.pathname === routeOf(profileAction)
                    ? 'page'
                    : undefined
                }
                className={`rounded-md px-2 py-1 text-sm text-[var(--hodei-text-muted)] hover:bg-[var(--hodei-surface-muted)] hover:text-[var(--hodei-text)] ${FOCUS_RING_CLASS}`}
              >
                {profileAction.title}
              </Link>
            )}
            {tokensOffered && tokensAction && routeOf(tokensAction) && (
              <Link
                to={routeOf(tokensAction)!}
                aria-current={
                  location.pathname === routeOf(tokensAction)
                    ? 'page'
                    : undefined
                }
                className={`rounded-md px-2 py-1 text-sm text-[var(--hodei-text-muted)] hover:bg-[var(--hodei-surface-muted)] hover:text-[var(--hodei-text)] ${FOCUS_RING_CLASS}`}
              >
                {tokensAction.title}
              </Link>
            )}
            <Button
              variant="outline"
              size="sm"
              onClick={handleLogout}
              className={`shrink-0 ${FOCUS_RING_CLASS}`}
              data-testid="header-logout"
            >
              Logout
            </Button>
          </div>

          <div className="flex items-center gap-2 lg:hidden">
            <button
              type="button"
              data-testid="header-theme-toggle-mobile"
              onClick={handleToggleTheme}
              aria-label={
                isDark ? 'Switch to light theme' : 'Switch to dark theme'
              }
              className={`inline-flex h-9 w-9 items-center justify-center rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text-muted)] hover:bg-[var(--hodei-surface-muted)] hover:text-[var(--hodei-text)] ${FOCUS_RING_CLASS}`}
            >
              {isDark ? (
                <Sun className="h-4 w-4" aria-hidden="true" />
              ) : (
                <Moon className="h-4 w-4" aria-hidden="true" />
              )}
            </button>
            <button
              ref={menuButtonRef}
              type="button"
              data-testid="header-mobile-menu-toggle"
              onClick={() => setMobileMenuOpen(prev => !prev)}
              aria-expanded={mobileMenuOpen}
              aria-controls="mobile-primary-nav"
              aria-label={
                mobileMenuOpen
                  ? 'Close navigation menu'
                  : 'Open navigation menu'
              }
              className={`inline-flex h-9 w-9 items-center justify-center rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] hover:bg-[var(--hodei-surface-muted)] ${FOCUS_RING_CLASS}`}
            >
              {mobileMenuOpen ? (
                <X className="h-5 w-5" aria-hidden="true" />
              ) : (
                <Menu className="h-5 w-5" aria-hidden="true" />
              )}
            </button>
          </div>
        </div>

        <dialog
          ref={mobileMenuDialogRef}
          id="mobile-primary-nav"
          aria-label="Mobile navigation menu"
          // Inert while collapsed, not just visually closed: an inert
          // subtree leaves the tab order, hit testing and the
          // accessibility tree even if author CSS ever overrides the
          // closed dialog's `display: none`. `aria-hidden` alone would
          // not leave the tab order, and warns while a closing link
          // still holds focus; inert blur is the behaviour we want.
          inert={!mobileMenuOpen}
          onCancel={event => {
            event.preventDefault();
            setMobileMenuOpen(false);
          }}
          onClose={() => {
            setMobileMenuOpen(false);
            menuButtonRef.current?.focus();
          }}
          className="fixed inset-x-0 top-16 m-0 max-h-[calc(100dvh-4rem)] w-full max-w-none overflow-y-auto border-0 bg-transparent p-4 text-[var(--hodei-text)] shadow-none backdrop:bg-black/40 lg:hidden"
        >
          <div className="rounded-lg border border-[var(--hodei-border)] bg-[var(--hodei-surface)] p-4 shadow-xl">
            <nav
              aria-label="Mobile primary navigation"
              className="flex flex-col gap-1"
              data-testid="header-nav-mobile"
            >
              {CANONICAL_NAV_ITEMS.map(item => {
                const active = isNavItemActive(location.pathname, item.id);
                return (
                  <Link
                    key={item.id}
                    to={item.to}
                    aria-current={active ? 'page' : undefined}
                    onClick={() => setMobileMenuOpen(false)}
                    className={navLinkClass(active)}
                    data-testid={`header-nav-mobile-${item.id}`}
                  >
                    {item.label}
                  </Link>
                );
              })}
              {profileOffered && profileAction && routeOf(profileAction) && (
                <Link
                  to={routeOf(profileAction)!}
                  aria-current={
                    location.pathname === routeOf(profileAction)
                      ? 'page'
                      : undefined
                  }
                  onClick={() => setMobileMenuOpen(false)}
                  className={navLinkClass(
                    location.pathname === routeOf(profileAction)
                  )}
                >
                  {profileAction.title}
                </Link>
              )}
              {tokensOffered && tokensAction && routeOf(tokensAction) && (
                <Link
                  to={routeOf(tokensAction)!}
                  aria-current={
                    location.pathname === routeOf(tokensAction)
                      ? 'page'
                      : undefined
                  }
                  onClick={() => setMobileMenuOpen(false)}
                  className={navLinkClass(
                    location.pathname === routeOf(tokensAction)
                  )}
                >
                  {tokensAction.title}
                </Link>
              )}
            </nav>

            <div className="mt-3 flex min-w-0 items-center justify-between gap-3 border-t border-[var(--hodei-border)] pt-3">
              <span
                className="min-w-0 truncate text-sm text-[var(--hodei-text-muted)]"
                title={user?.name ?? 'User'}
              >
                Welcome, {user?.name ?? 'User'}
              </span>
              <Button
                variant="outline"
                size="sm"
                onClick={handleLogout}
                className={FOCUS_RING_CLASS}
                data-testid="header-logout-mobile"
              >
                Logout
              </Button>
            </div>
          </div>
        </dialog>
      </div>
    </header>
  );
};

export default Header;
