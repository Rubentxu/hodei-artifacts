/**
 * One notification, rendered once (HSP-514).
 *
 * The application mounts the notification provider once, in App, so the
 * sign-in error on the login page (outside the authenticated layout) is
 * shown too. The authenticated layout used to mount a second provider of
 * its own: after sign-in navigated into the layout, both providers
 * rendered the same store list and the welcome toast appeared twice,
 * stacked over the header.
 */
import { screen } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { beforeEach, describe, expect, it } from 'vitest';

import { NotificationProvider } from '@/components/providers/NotificationProvider';
import { MainLayout } from '@/components/templates/MainLayout';
import { useUIStore } from '@/shared/stores/ui.store';
import { render } from '@/shared/test/test-utils';

const renderLikeTheApplication = () =>
  render(
    <MemoryRouter initialEntries={['/']}>
      {/* The single provider of App.tsx, beside the routed tree. */}
      <NotificationProvider />
      <Routes>
        <Route element={<MainLayout />}>
          <Route index element={<div>Home</div>} />
        </Route>
      </Routes>
    </MemoryRouter>
  );

describe('notifications inside the authenticated layout', () => {
  beforeEach(() => {
    useUIStore.getState().clearNotifications();
    // duration 0: the toast stays until closed, so the count below
    // measures rendering and not the auto-dismiss timers.
    useUIStore.getState().addNotification({
      type: 'success',
      title: 'Signed in',
      message: 'The service accepted your access token.',
      duration: 0,
    });
  });

  it('renders the welcome notification exactly once', () => {
    renderLikeTheApplication();

    expect(screen.getAllByText('Signed in')).toHaveLength(1);
    expect(
      screen.getAllByText('The service accepted your access token.')
    ).toHaveLength(1);
  });

  it('places the toasts below the header, never over the user zone', () => {
    renderLikeTheApplication();

    // The header is 61px tall (py-3 row of h-9 controls plus its border);
    // the fixed container starts at top-16 (64px) and its padding puts
    // the first toast below the header at every width.
    const container = screen.getByText('Signed in').closest('.fixed');
    expect(container?.className).toContain('top-16');
    expect(container?.className).not.toMatch(/\btop-0\b/);
  });
});
