import { useEffect } from 'react';
import { Outlet, useHref, useLocation } from 'react-router-dom';
import { useQueryClient } from '@tanstack/react-query';
import { Header } from '@/components/layout/Header';
import { CommandPalette } from '@/features/console/components/CommandPalette';
import { WebMcpTools } from '@/features/console/components/WebMcpTools';
import { attachQueryClientSessionIsolation } from '@/shared/lib/react-query';
import {
  selectPrincipalSessionKey,
  useAuthStore,
} from '@/shared/stores/auth.store';

const MainLayout = () => {
  const queryClient = useQueryClient();
  const session = useAuthStore(selectPrincipalSessionKey);
  const location = useLocation();
  // A fragment alone resolves against the build's base, not the current document.
  const mainContentHref = useHref({
    pathname: location.pathname,
    search: location.search,
    hash: '#main-content',
  });

  // Ensure whatever QueryClient is mounted (singleton in app or custom client
  // in tests) clears and cancels queries on auth session epoch changes.
  useEffect(() => {
    return attachQueryClientSessionIsolation(queryClient);
  }, [queryClient]);

  return (
    <div className="min-h-screen bg-[var(--hodei-canvas)] text-[var(--hodei-text)] transition-colors">
      <a
        href={mainContentHref}
        className="sr-only focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:z-50 focus:rounded-md focus:bg-[var(--hodei-slate)] focus:px-4 focus:py-2 focus:text-sm focus:font-medium focus:text-white focus:outline-none focus:ring-2 focus:ring-[var(--hodei-focus-ring)]"
      >
        Skip to main content
      </a>
      <Header />
      {/* The command palette (Ctrl-K) lives in the authenticated
          layout, so it opens from any signed-in screen and from
          no other. It is additive: the navigation above works
          exactly as it did without it. */}
      <CommandPalette />
      {/* The WebMCP bridge (HSP-531), likewise in the authenticated
          layout only: with no page-level agent runtime it renders
          nothing and asks for nothing. */}
      <WebMcpTools />
      <main
        id="main-content"
        tabIndex={-1}
        className="container mx-auto px-4 py-6 sm:px-6 focus:outline-none"
      >
        <Outlet key={session} />
      </main>
      {/* Notifications render once, from App: a second mount here
          rendered the same list again after sign-in (HSP-514). */}
    </div>
  );
};

export default MainLayout;
