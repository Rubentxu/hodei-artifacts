/**
 * The gate of the administrative surface, against the service.
 *
 * The administrative area of the console opens for a principal the
 * service admits, and not for everybody who happens to hold a valid
 * credential. What is measured here is that the area opens for the
 * principal the service admits, that a refusal is explained as a refusal
 * (403) while the session stays open, that the absence of an answer is
 * told apart from a refusal, and that the credential of the session is
 * never written to a storage.
 */

import { act } from '@testing-library/react';
import { http, HttpResponse } from 'msw';
import { MemoryRouter, useLocation } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, type Mock } from 'vitest';

import { AdministrativeRequired } from '@/shared/components/ProtectedRoute';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import { render, screen, within } from '@/shared/test/test-utils';
import type { User } from '@/shared/types';

/** Two principals of the same account. */
const principalA: User = {
  id: 'hrn:hodei:iam::acme:User/alice',
  email: 'alice@acme.example',
  name: 'Alice',
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

const principalB: User = {
  id: 'hrn:hodei:iam::acme:User/bob',
  email: 'bob@acme.example',
  name: 'Bob',
  role: 'unknown',
  createdAt: '2026-01-01T00:00:00Z',
};

const LocationDisplay = () => {
  const location = useLocation();
  return <div data-testid="current-pathname">{location.pathname}</div>;
};

const Administration = () => (
  <AdministrativeRequired>
    <div data-testid="administration-area">Administration</div>
  </AdministrativeRequired>
);

const renderAdministration = async () => {
  let view!: ReturnType<typeof render>;
  // The question to the service is asked from an effect, so the answer
  // arrives after the first render: the tree is rendered inside an act
  // that waits for it.
  await act(async () => {
    view = render(
      <MemoryRouter initialEntries={['/admin']}>
        <Administration />
        <LocationDisplay />
      </MemoryRouter>
    );
  });
  return view;
};

/** The answer of the service for the principal that asks. */
const answerOf = (forPrincipal: 'a' | 'b') =>
  http.get('/api/v1/iam/policies', ({ request }) => {
    const authorization = request.headers.get('authorization') ?? '';
    if (authorization === `Bearer token-${forPrincipal}`) {
      return HttpResponse.json({ policies: [] });
    }
    return HttpResponse.json(
      { error: 'forbidden', message: 'administrative API disabled' },
      { status: 403 }
    );
  });

describe('the gate of the administrative surface', () => {
  beforeEach(() => {
    useAuthStore.getState().logout();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
  });

  it('opens the area for the principal the service admits', async () => {
    server.use(answerOf('a'));
    useAuthStore.getState().login(principalA, 'token-a');

    await renderAdministration();

    await act(async () => {
      expect(
        await screen.findByTestId('administration-area')
      ).toBeInTheDocument();
    });
    expect(
      screen.queryByTestId('administrative-denied')
    ).not.toBeInTheDocument();
  });

  it('explains a refusal with 403 and keeps the session open', async () => {
    server.use(answerOf('a'));
    useAuthStore.getState().login(principalB, 'token-b');

    await renderAdministration();

    let refusal!: HTMLElement;
    await act(async () => {
      refusal = await screen.findByTestId('administrative-denied');
    });
    expect(refusal).toHaveTextContent('403');
    expect(refusal).toHaveTextContent('session stays open');
    expect(screen.queryByTestId('administration-area')).not.toBeInTheDocument();

    // The refusal enumerates the sections of the area it closes and
    // the administrator role each of them requires, so a principal
    // without it can know what is behind the gate. The enumeration
    // carries section names only: no datum of this principal or of
    // any other.
    expect(refusal).toHaveTextContent('requires an administrator role');
    for (const section of [
      'User Management',
      'Access Policies',
      'Policy Studio',
      'API Tokens',
    ]) {
      const row = within(refusal).getByTestId(
        `administrative-section-${section}`
      );
      expect(row).toHaveTextContent(section);
    }
    // Sections this deployment does not declare are named with that
    // fact instead of the administrator badge: with the default
    // capabilities answer neither user nor token management is
    // declared, so even an administrator could not use those two
    // here, and the refusal must not promise otherwise.
    await within(refusal).findAllByText('Not available in this deployment');
    const rowOf = (section: string) =>
      within(refusal).getByTestId(`administrative-section-${section}`);
    expect(rowOf('User Management')).toHaveTextContent(
      'Not available in this deployment'
    );
    expect(rowOf('API Tokens')).toHaveTextContent(
      'Not available in this deployment'
    );
    expect(rowOf('Access Policies')).toHaveTextContent(
      'Requires administrator'
    );
    expect(rowOf('Policy Studio')).toHaveTextContent('Requires administrator');
    expect(within(refusal).getAllByText('Requires administrator')).toHaveLength(
      2
    );
    expect(refusal).not.toHaveTextContent('bob@acme.example');
    expect(refusal).not.toHaveTextContent('alice@acme.example');
    expect(refusal).not.toHaveTextContent(principalA.id);
    expect(refusal).not.toHaveTextContent(principalB.id);
    // The sections are named, not linked: each would answer with this
    // same refusal.
    expect(within(refusal).queryByRole('link')).not.toBeInTheDocument();

    // The refusal is not the end of the session: the credential is still
    // in the memory of the page and the console did not send the
    // principal away.
    const state = useAuthStore.getState();
    expect(state.isAuthenticated).toBe(true);
    expect(state.token).toBe('token-b');
    expect(state.user?.id).toBe(principalB.id);
    expect(screen.getByTestId('current-pathname')).toHaveTextContent('/admin');
  });

  it('tells the absence of an answer apart from a refusal', async () => {
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json(
          { error: 'not_found', message: 'no route' },
          { status: 404 }
        )
      )
    );
    useAuthStore.getState().login(principalA, 'token-a');

    await renderAdministration();

    await act(async () => {
      expect(
        await screen.findByTestId('administrative-undetermined')
      ).toBeInTheDocument();
    });
    expect(
      screen.queryByTestId('administrative-denied')
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId('administration-area')).not.toBeInTheDocument();
  });

  it('keeps the credential of the session out of the storages', async () => {
    server.use(answerOf('a'));
    useAuthStore.getState().login(principalA, 'token-a');

    await renderAdministration();

    await act(async () => {
      expect(
        await screen.findByTestId('administration-area')
      ).toBeInTheDocument();
    });

    const written = (
      globalThis.localStorage.setItem as unknown as Mock
    ).mock.calls
      .map(call => String(call[1] ?? ''))
      .filter(value => value.includes('token-a'));
    expect(written).toEqual([]);
  });
});
