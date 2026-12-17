import { Link, useHref, useLocation, useNavigate } from 'react-router-dom';
import { Card } from '@/components/ui/Card';
import { Button } from '@/components/ui/Button';
import { useAuth } from '@/shared/stores/auth.store';

const primaryLinkClass =
  'inline-flex items-center justify-center rounded-md bg-[var(--hodei-action)] px-4 py-2 text-sm font-medium text-[var(--hodei-action-foreground)] transition-colors hover:bg-[var(--hodei-action-hover)] focus:outline-none focus:ring-2 focus:ring-[var(--hodei-focus-ring)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)]';

const secondaryLinkClass =
  'inline-flex items-center justify-center rounded-md border border-[var(--hodei-border)] bg-[var(--hodei-surface)] px-4 py-2 text-sm font-medium text-[var(--hodei-text)] transition-colors hover:bg-[var(--hodei-surface-muted)] focus:outline-none focus:ring-2 focus:ring-[var(--hodei-focus-ring)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)]';

/**
 * The catch-all screen for an address with no page.
 *
 * This route matches outside the authenticated layout, so no layout
 * provides its landmarks: like the sign-in page, it owns its single
 * main landmark and its skip link. The document title the router
 * applies for this route, the one heading and the notice all name the
 * same state.
 *
 * Continuing never depends on a previous screen. A signed-in session
 * is sent to the overview (and from there to any screen it may use);
 * a session that has not signed in is sent to sign-in. Going back is
 * offered only when the router arrived here by an in-app navigation
 * (the initial document load keeps the `default` location key): then
 * back returns to the previous screen with its path and query intact,
 * while a direct address, a bookmark or a new tab has no such screen
 * to return to and is not offered a dead control.
 */
const NotFound = () => {
  const { isAuthenticated, token, user } = useAuth();
  const hasActiveSession = isAuthenticated && Boolean(token ?? user);
  const navigate = useNavigate();
  const location = useLocation();
  // A fragment alone resolves against the build's base, not the current
  // document: the skip link follows the same rule as the other shells.
  const mainContentHref = useHref({
    pathname: location.pathname,
    search: location.search,
    hash: '#main-content',
  });
  const canGoBack = location.key !== 'default';

  return (
    <div className="flex min-h-screen flex-col bg-[var(--hodei-canvas)] text-[var(--hodei-text)]">
      <a
        href={mainContentHref}
        className="sr-only focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:z-50 focus:rounded-md focus:bg-[var(--hodei-slate)] focus:px-4 focus:py-2 focus:text-sm focus:font-medium focus:text-white focus:outline-none focus:ring-2 focus:ring-[var(--hodei-focus-ring)]"
      >
        Skip to main content
      </a>
      <header className="border-b border-[var(--hodei-border)] bg-[var(--hodei-surface)]">
        <div className="container mx-auto px-4 py-3 sm:px-6">
          <div className="flex items-center gap-2">
            <span
              className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-[var(--hodei-slate)] text-xs font-semibold text-white"
              aria-hidden="true"
            >
              HA
            </span>
            <span className="text-lg font-bold tracking-tight text-[var(--hodei-text)]">
              Hodei Artifacts
            </span>
          </div>
        </div>
      </header>
      <main
        id="main-content"
        tabIndex={-1}
        className="flex flex-1 items-center justify-center px-4 py-12 sm:px-6 lg:px-8 focus:outline-none"
      >
        <div className="w-full max-w-md">
          <Card className="p-8 text-center">
            <p
              aria-hidden="true"
              className="mb-4 text-7xl font-bold text-[var(--hodei-text-faint)]"
            >
              404
            </p>
            <h1 className="mb-4 text-2xl font-bold text-[var(--hodei-text)]">
              Page not found
            </h1>
            <p className="mb-6 text-[var(--hodei-text-muted)]">
              Sorry, we couldn&apos;t find the page you&apos;re looking for:{' '}
              {location.pathname} has no page in this console.
            </p>
            <nav
              aria-label="Ways to continue"
              className="flex flex-col items-stretch justify-center gap-3 sm:flex-row"
            >
              {hasActiveSession ? (
                <>
                  <Link to="/" className={primaryLinkClass}>
                    Go to the overview
                  </Link>
                  <Link to="/console/browse" className={secondaryLinkClass}>
                    Browse artifacts
                  </Link>
                </>
              ) : (
                <Link to="/login" className={primaryLinkClass}>
                  Go to sign in
                </Link>
              )}
              {canGoBack && (
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => navigate(-1)}
                >
                  Go back
                </Button>
              )}
            </nav>
          </Card>
        </div>
      </main>
    </div>
  );
};

export default NotFound;
