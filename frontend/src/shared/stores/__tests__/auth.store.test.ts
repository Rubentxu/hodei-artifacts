import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { STORAGE_KEYS } from '@/shared/constants';
import {
  consumeReturnTo,
  createAuthStore,
  peekReturnTo,
  rememberReturnTo,
  selectPrincipalSessionKey,
  useAuthStore,
} from '@/shared/stores/auth.store';
import type { User } from '@/shared/types';

const alice: User = {
  id: 'hrn:hodei:iam::acme:User/alice',
  email: 'alice@acme.example',
  name: 'Alice',
  role: 'admin',
  createdAt: '2026-01-01T00:00:00Z',
};

const bob: User = {
  id: 'hrn:hodei:iam::acme:User/bob',
  email: 'bob@acme.example',
  name: 'Bob',
  role: 'user',
  createdAt: '2026-01-01T00:00:00Z',
};

const createBackingStorage = () => {
  const backing = new Map<string, string>();
  return {
    backing,
    storage: {
      getItem: vi.fn((key: string) => backing.get(key) ?? null),
      setItem: vi.fn((key: string, value: string) => {
        backing.set(key, value);
      }),
      removeItem: vi.fn((key: string) => {
        backing.delete(key);
      }),
      clear: vi.fn(() => {
        backing.clear();
      }),
      key: vi.fn((index: number) => Array.from(backing.keys())[index] ?? null),
      get length() {
        return backing.size;
      },
    },
  };
};

describe('auth store tab-scoped session persistence (HSP-513, ex HSP-337)', () => {
  const originalLocalStorage = globalThis.localStorage;
  const originalSessionStorage = globalThis.sessionStorage;

  let localMock: ReturnType<typeof createBackingStorage>;
  let sessionMock: ReturnType<typeof createBackingStorage>;

  beforeEach(() => {
    localMock = createBackingStorage();
    sessionMock = createBackingStorage();
    globalThis.localStorage = localMock.storage;
    globalThis.sessionStorage = sessionMock.storage;
    useAuthStore.getState().logout();
    localMock.storage.setItem.mockClear();
    localMock.storage.removeItem.mockClear();
    sessionMock.storage.setItem.mockClear();
  });

  afterEach(() => {
    useAuthStore.getState().logout();
    globalThis.localStorage = originalLocalStorage;
    globalThis.sessionStorage = originalSessionStorage;
  });

  it('persists the session to sessionStorage only, never to localStorage', () => {
    const initialEpoch = useAuthStore.getState().sessionEpoch;
    const secretToken = 'eyJhbGciOiJSUzI1NiJ9.super-sensitive-bearer.sig';

    useAuthStore.getState().login(alice, secretToken);

    const state = useAuthStore.getState();
    expect(state.isAuthenticated).toBe(true);
    expect(state.user).toEqual(alice);
    expect(state.token).toBe(secretToken);
    expect(state.sessionEpoch).toBe(initialEpoch + 1);

    // The tab storage holds the session so a reload keeps it; the
    // long-lived storage never holds the credential (HSP-337, HSP-513).
    expect(localMock.storage.setItem).not.toHaveBeenCalled();
    expect(localMock.backing.get(STORAGE_KEYS.AUTH_TOKEN)).toBeUndefined();
    expect(
      Array.from(localMock.backing.values()).some(v => v.includes(secretToken))
    ).toBe(false);
    expect(sessionMock.backing.get(STORAGE_KEYS.AUTH_SESSION)).toContain(
      secretToken
    );
    expect(
      JSON.parse(sessionMock.backing.get(STORAGE_KEYS.AUTH_SESSION)!)
    ).toEqual({ user: alice, token: secretToken });

    // Rotating the token directly rotates the persisted session too.
    useAuthStore.getState().setToken('rotated-token');
    expect(useAuthStore.getState().token).toBe('rotated-token');
    expect(useAuthStore.getState().sessionEpoch).toBe(initialEpoch + 2);
    expect(sessionMock.backing.get(STORAGE_KEYS.AUTH_SESSION)).toContain(
      'rotated-token'
    );
    expect(localMock.storage.setItem).not.toHaveBeenCalled();
    expect(localMock.backing.size).toBe(0);
  });

  it('restores the session in a fresh store, as a reload would (HSP-513)', () => {
    useAuthStore.getState().login(alice, 'reload-surviving-token');

    const reloaded = createAuthStore();
    const state = reloaded.getState();

    expect(state.isAuthenticated).toBe(true);
    expect(state.user).toEqual(alice);
    expect(state.token).toBe('reload-surviving-token');
    expect(localMock.backing.size).toBe(0);
  });

  it('starts anonymous and forgets a persisted payload that is not a session', () => {
    sessionMock.backing.set(STORAGE_KEYS.AUTH_SESSION, '{not json');

    const freshStore = createAuthStore();
    const state = freshStore.getState();

    expect(state.user).toBeNull();
    expect(state.token).toBeNull();
    expect(state.isAuthenticated).toBe(false);
    expect(sessionMock.backing.has(STORAGE_KEYS.AUTH_SESSION)).toBe(false);
  });

  it('clears the persisted session when the token is cleared directly', () => {
    useAuthStore.getState().login(alice, 'active-token');
    expect(sessionMock.backing.has(STORAGE_KEYS.AUTH_SESSION)).toBe(true);

    useAuthStore.getState().setToken(null);

    expect(sessionMock.backing.has(STORAGE_KEYS.AUTH_SESSION)).toBe(false);
    const reloaded = createAuthStore();
    expect(reloaded.getState().isAuthenticated).toBe(false);
    expect(reloaded.getState().token).toBeNull();
  });

  it('remembers a return-to destination until sign-in consumes it', () => {
    rememberReturnTo('/console/repositories?sort=name#selected');
    expect(sessionMock.backing.get(STORAGE_KEYS.RETURN_TO)).toBe(
      '/console/repositories?sort=name#selected'
    );
    expect(peekReturnTo()).toBe('/console/repositories?sort=name#selected');

    expect(consumeReturnTo()).toBe(
      '/console/repositories?sort=name#selected'
    );
    expect(peekReturnTo()).toBeNull();
    expect(sessionMock.backing.has(STORAGE_KEYS.RETURN_TO)).toBe(false);

    // The sign-in page itself and addresses elsewhere are never remembered.
    rememberReturnTo('/login');
    rememberReturnTo('//evil.example/phish');
    rememberReturnTo('console/repositories');
    expect(peekReturnTo()).toBeNull();

    // Spellings the router also matches against the sign-in route are
    // the sign-in page too (HSP-513): never remembered, never read back.
    for (const variant of [
      '/login/',
      '/LOGIN',
      '/Login/',
      '/login?next=/console',
      '/login#top',
      '/LOGIN/',
    ]) {
      rememberReturnTo(variant);
      expect(peekReturnTo()).toBeNull();
      sessionMock.backing.set(STORAGE_KEYS.RETURN_TO, variant);
      expect(peekReturnTo()).toBeNull();
      sessionMock.backing.delete(STORAGE_KEYS.RETURN_TO);
    }

    // A merely similar path is not the sign-in page and is still kept.
    rememberReturnTo('/login-settings');
    expect(peekReturnTo()).toBe('/login-settings');
    expect(consumeReturnTo()).toBe('/login-settings');
  });

  it('does not rehydrate legacy tokens stored in localStorage and purges them on initialization', () => {
    localMock.backing.set(
      STORAGE_KEYS.AUTH_TOKEN,
      JSON.stringify({
        state: {
          user: alice,
          token: 'legacy-persisted-token',
          isAuthenticated: true,
        },
        version: 0,
      })
    );

    const freshStore = createAuthStore();
    const state = freshStore.getState();

    expect(state.user).toBeNull();
    expect(state.token).toBeNull();
    expect(state.isAuthenticated).toBe(false);
    expect(localMock.storage.removeItem).toHaveBeenCalledWith(
      STORAGE_KEYS.AUTH_TOKEN
    );
    expect(localMock.backing.has(STORAGE_KEYS.AUTH_TOKEN)).toBe(false);
  });

  it('clears in-memory credentials, bumps sessionEpoch, and purges legacy storage on logout', () => {
    useAuthStore.getState().login(alice, 'active-token');
    const loggedInEpoch = useAuthStore.getState().sessionEpoch;
    expect(sessionMock.backing.has(STORAGE_KEYS.AUTH_SESSION)).toBe(true);
    rememberReturnTo('/console/usage');

    // Simulate an external stale entry left in localStorage.
    localMock.backing.set(STORAGE_KEYS.AUTH_TOKEN, '{"token":"stale"}');
    localMock.storage.removeItem.mockClear();

    useAuthStore.getState().logout();

    const afterLogout = useAuthStore.getState();
    expect(afterLogout.user).toBeNull();
    expect(afterLogout.token).toBeNull();
    expect(afterLogout.isAuthenticated).toBe(false);
    expect(afterLogout.sessionEpoch).toBe(loggedInEpoch + 1);
    expect(localMock.storage.removeItem).toHaveBeenCalledWith(
      STORAGE_KEYS.AUTH_TOKEN
    );
    expect(localMock.backing.has(STORAGE_KEYS.AUTH_TOKEN)).toBe(false);
    // The persisted session and any remembered destination die with it:
    // a reload after logout starts anonymous (HSP-513).
    expect(sessionMock.storage.removeItem).toHaveBeenCalledWith(
      STORAGE_KEYS.AUTH_SESSION
    );
    expect(sessionMock.backing.has(STORAGE_KEYS.AUTH_SESSION)).toBe(false);
    expect(peekReturnTo()).toBeNull();
    expect(createAuthStore().getState().isAuthenticated).toBe(false);
  });

  it('bumps sessionEpoch and derives a credential-free principal session key across principal switches', () => {
    useAuthStore.getState().login(alice, 'secret-token-alice');
    const keyA = selectPrincipalSessionKey(useAuthStore.getState());
    expect(keyA).toContain(alice.id);
    expect(keyA).not.toContain('secret-token-alice');

    useAuthStore.getState().login(bob, 'secret-token-bob');
    const keyB = selectPrincipalSessionKey(useAuthStore.getState());
    expect(keyB).toContain(bob.id);
    expect(keyB).not.toContain('secret-token-bob');
    expect(keyB).not.toBe(keyA);
  });
});
