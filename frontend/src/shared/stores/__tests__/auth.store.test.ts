import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { STORAGE_KEYS } from '@/shared/constants';
import {
  createAuthStore,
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

describe('auth store in-memory credential hardening (HSP-337)', () => {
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

  it('keeps bearer credentials strictly in memory and never writes tokens to localStorage or sessionStorage', () => {
    const initialEpoch = useAuthStore.getState().sessionEpoch;
    const secretToken = 'eyJhbGciOiJSUzI1NiJ9.super-sensitive-bearer.sig';

    useAuthStore.getState().login(alice, secretToken);

    const state = useAuthStore.getState();
    expect(state.isAuthenticated).toBe(true);
    expect(state.user).toEqual(alice);
    expect(state.token).toBe(secretToken);
    expect(state.sessionEpoch).toBe(initialEpoch + 1);

    expect(localMock.storage.setItem).not.toHaveBeenCalled();
    expect(sessionMock.storage.setItem).not.toHaveBeenCalled();
    expect(localMock.backing.get(STORAGE_KEYS.AUTH_TOKEN)).toBeUndefined();
    expect(
      Array.from(localMock.backing.values()).some(v => v.includes(secretToken))
    ).toBe(false);
    expect(
      Array.from(sessionMock.backing.values()).some(v =>
        v.includes(secretToken)
      )
    ).toBe(false);

    // Updating the token directly must also stay strictly in memory.
    useAuthStore.getState().setToken('rotated-in-memory-token');
    expect(useAuthStore.getState().token).toBe('rotated-in-memory-token');
    expect(useAuthStore.getState().sessionEpoch).toBe(initialEpoch + 2);
    expect(localMock.storage.setItem).not.toHaveBeenCalled();
    expect(localMock.backing.size).toBe(0);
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
