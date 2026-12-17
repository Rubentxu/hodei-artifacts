import { create } from 'zustand';
import { STORAGE_KEYS } from '@/shared/constants';
import {
  type AdministrativeCapability,
  type AdministrativeVerdict,
  theAdministrativeCapabilityOf,
} from '@/shared/api/session';
import type { User } from '@/shared/types';

export interface AuthState {
  // Authentication state
  user: User | null;
  token: string | null;
  isAuthenticated: boolean;
  /** Monotonically increasing counter bumped on login, logout, or principal/token change. */
  sessionEpoch: number;
  /**
   * What the service said about the administrative surface, for the
   * session that is open right now.
   *
   * The answer belongs to the principal that asked for it, so it is
   * forgotten whenever the principal or the credential changes: a verdict
   * of one principal can never be read as the verdict of another one,
   * not even when both belong to the same account.
   */
  administrativeCapability: AdministrativeCapability;

  // Actions
  login: (user: User, token: string) => void;
  logout: () => void;
  setUser: (user: User | null) => void;
  setToken: (token: string | null) => void;
  /** Asks the service what the principal may do, and remembers the answer. */
  probeAdministrativeCapability: () => Promise<AdministrativeVerdict>;

  // Loading states
  isLoading: boolean;
  setIsLoading: (loading: boolean) => void;

  // Error state
  error: string | null;
  setError: (error: string | null) => void;
  clearError: () => void;
}

/**
 * Purges any legacy persisted auth payload from `localStorage`.
 *
 * Identity storage contract (HSP-337, revised by HSP-513): the credential is
 * never kept in `localStorage`, where it would outlive the tab. It is kept
 * in `sessionStorage` instead, bounded to the tab: a reload or a direct
 * link keeps the session, closing the tab ends it. Calling this on store
 * initialization, login, and logout removes stale entries written by
 * earlier builds.
 */
export const purgeLegacyPersistedAuthStorage = (): void => {
  try {
    if (
      typeof globalThis !== 'undefined' &&
      typeof globalThis.localStorage !== 'undefined' &&
      typeof globalThis.localStorage.removeItem === 'function'
    ) {
      globalThis.localStorage.removeItem(STORAGE_KEYS.AUTH_TOKEN);
    }
  } catch {
    // Ignore storage access errors in restricted/private browser contexts.
  }
};

/** The tab-scoped storage, when the browser allows reaching it at all. */
const tabStorage = (): Storage | undefined => {
  try {
    if (typeof globalThis === 'undefined') return undefined;
    const storage = (globalThis as { sessionStorage?: Storage })
      .sessionStorage;
    return storage && typeof storage.getItem === 'function'
      ? storage
      : undefined;
  } catch {
    // Access itself can throw where storage is blocked: no persistence then.
    return undefined;
  }
};

/** Writes the open session to the tab storage, replacing any previous one. */
export const persistSession = (user: User | null, token: string): void => {
  try {
    tabStorage()?.setItem(
      STORAGE_KEYS.AUTH_SESSION,
      JSON.stringify({ user, token })
    );
  } catch {
    // Ignore storage access errors in restricted/private browser contexts.
  }
};

/** Forgets the persisted session: the next reload starts anonymous. */
export const clearPersistedSession = (): void => {
  try {
    tabStorage()?.removeItem(STORAGE_KEYS.AUTH_SESSION);
  } catch {
    // Ignore storage access errors in restricted/private browser contexts.
  }
};

/**
 * The session a previous page load left in the tab storage, when there is
 * one worth restoring.
 *
 * A payload that is not a session --unreadable, or without a credential,
 * or with a principal that carries no id-- is forgotten instead of being
 * restored: storage is not an authority, the service still decides on
 * every call whether the credential is accepted.
 */
export const readPersistedSession = (): {
  user: User | null;
  token: string;
} | null => {
  let raw: string | null | undefined;
  try {
    raw = tabStorage()?.getItem(STORAGE_KEYS.AUTH_SESSION);
  } catch {
    return null;
  }
  if (!raw) return null;

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    clearPersistedSession();
    return null;
  }

  const candidate = parsed as { user?: unknown; token?: unknown } | null;
  const token = candidate?.token;
  if (typeof token !== 'string' || token.length === 0) {
    clearPersistedSession();
    return null;
  }

  const user = candidate?.user;
  if (user === null || user === undefined) {
    return { user: null, token };
  }
  if (
    typeof user !== 'object' ||
    typeof (user as User).id !== 'string' ||
    (user as User).id.length === 0
  ) {
    clearPersistedSession();
    return null;
  }
  return { user: user as User, token };
};

/**
 * Whether a remembered destination is one sign-in may return to: a path of
 * this console, never the sign-in page itself and never an address elsewhere.
 */
const isReturnTo = (path: unknown): path is string => {
  if (typeof path !== 'string') return false;
  // The router also matches '/login/' and '/LOGIN' against the sign-in
  // route, so those spellings are the sign-in page too (HSP-513).
  const pathname = path.split(/[?#]/)[0].toLowerCase();
  return (
    path.startsWith('/') &&
    !path.startsWith('//') &&
    pathname !== '/login' &&
    !pathname.startsWith('/login/')
  );
};

/**
 * Remembers where a protected route was heading when it sent the session
 * to sign in, so sign-in can return there even when the navigation state
 * that carried the destination did not survive.
 */
export const rememberReturnTo = (path: string): void => {
  if (!isReturnTo(path)) return;
  try {
    tabStorage()?.setItem(STORAGE_KEYS.RETURN_TO, path);
  } catch {
    // Ignore storage access errors in restricted/private browser contexts.
  }
};

/** The destination remembered for sign-in, when there is a usable one. */
export const peekReturnTo = (): string | null => {
  try {
    const remembered = tabStorage()?.getItem(STORAGE_KEYS.RETURN_TO);
    return isReturnTo(remembered) ? remembered : null;
  } catch {
    return null;
  }
};

/** Reads the remembered destination and forgets it, sign-in having landed. */
export const consumeReturnTo = (): string | null => {
  const remembered = peekReturnTo();
  try {
    tabStorage()?.removeItem(STORAGE_KEYS.RETURN_TO);
  } catch {
    // Ignore storage access errors in restricted/private browser contexts.
  }
  return remembered;
};

/**
 * Derives a cache-safe session identifier without exposing raw credentials.
 *
 * The identifier carries the epoch of the session and not only the
 * principal: two sessions of the same account --two principals, or the
 * same principal with another credential-- are two sessions, and the
 * cache of one of them must never answer for the other.
 */
export const selectPrincipalSessionKey = (
  state: Pick<AuthState, 'user' | 'token' | 'sessionEpoch'>
): string => {
  const principal =
    state.user?.id ?? (state.token ? 'authenticated' : 'anonymous');
  return `${principal}:${state.sessionEpoch}`;
};

/**
 * Creates the auth store, restoring the session the tab storage kept.
 *
 * The restored credential is carried, not trusted: the service still
 * decides on every call whether it is accepted, and a 401 ends the
 * restored session like any other. Restoring synchronously is what keeps
 * a reload or a direct link on its own page instead of bouncing through
 * the sign-in page first.
 */
export const createAuthStore = () => {
  purgeLegacyPersistedAuthStorage();
  const restored = readPersistedSession();

  return create<AuthState>()((set, get) => ({
    // Initial state — restored from the tab storage, never from localStorage.
    user: restored?.user ?? null,
    token: restored?.token ?? null,
    isAuthenticated: Boolean(restored?.token),
    sessionEpoch: 0,
    administrativeCapability: 'unknown',
    isLoading: false,
    error: null,

    // Actions
    login: (user, token) => {
      purgeLegacyPersistedAuthStorage();
      persistSession(user, token);
      set(state => ({
        user,
        token,
        isAuthenticated: true,
        sessionEpoch: state.sessionEpoch + 1,
        // A new principal has to be asked about: the answer of the
        // previous one is not an answer about this one.
        administrativeCapability: 'unknown',
        error: null,
        isLoading: false,
      }));
    },

    logout: () => {
      purgeLegacyPersistedAuthStorage();
      clearPersistedSession();
      consumeReturnTo();
      set(state => ({
        user: null,
        token: null,
        isAuthenticated: false,
        sessionEpoch: state.sessionEpoch + 1,
        administrativeCapability: 'unknown',
        error: null,
        isLoading: false,
      }));
    },

    setUser: user => {
      set(state => {
        const principalChanged =
          user?.id !== state.user?.id || Boolean(user) !== Boolean(state.user);
        return {
          user,
          isAuthenticated: Boolean(user ?? state.token),
          sessionEpoch: principalChanged
            ? state.sessionEpoch + 1
            : state.sessionEpoch,
          administrativeCapability: principalChanged
            ? 'unknown'
            : state.administrativeCapability,
        };
      });
      // Only a credential can be restored; a user without one is not a
      // session a reload could bring back.
      const token = get().token;
      if (token) persistSession(user, token);
    },

    setToken: token => {
      set(state => ({
        token,
        isAuthenticated: Boolean(token),
        sessionEpoch:
          token !== state.token ? state.sessionEpoch + 1 : state.sessionEpoch,
        administrativeCapability:
          token !== state.token ? 'unknown' : state.administrativeCapability,
      }));
      if (token) {
        persistSession(get().user, token);
      } else {
        clearPersistedSession();
      }
    },

    probeAdministrativeCapability: async () => {
      const { token, sessionEpoch } = get();
      if (!token) {
        set({ administrativeCapability: 'unknown' });
        return 'undetermined';
      }

      const verdict = await theAdministrativeCapabilityOf(token);

      // The answer belongs to the session that asked for it. A session
      // that changed while the service was answering must not keep it:
      // otherwise the verdict of one principal would be read as the
      // verdict of the next one.
      if (get().sessionEpoch !== sessionEpoch) {
        return verdict;
      }

      set({ administrativeCapability: verdict });
      return verdict;
    },

    setIsLoading: isLoading => set({ isLoading }),

    setError: error => set({ error }),

    clearError: () => set({ error: null }),
  }));
};

export const useAuthStore = createAuthStore();

// Convenience hooks for specific auth actions
export const useAuth = () => {
  const user = useAuthStore(state => state.user);
  const token = useAuthStore(state => state.token);
  const isAuthenticated = useAuthStore(state => state.isAuthenticated);
  const sessionEpoch = useAuthStore(state => state.sessionEpoch);
  const isLoading = useAuthStore(state => state.isLoading);
  const error = useAuthStore(state => state.error);

  const login = useAuthStore(state => state.login);
  const logout = useAuthStore(state => state.logout);
  const setUser = useAuthStore(state => state.setUser);
  const setToken = useAuthStore(state => state.setToken);
  const setIsLoading = useAuthStore(state => state.setIsLoading);
  const setError = useAuthStore(state => state.setError);
  const clearError = useAuthStore(state => state.clearError);

  return {
    user,
    token,
    isAuthenticated,
    sessionEpoch,
    isLoading,
    error,
    login,
    logout,
    setUser,
    setToken,
    setIsLoading,
    setError,
    clearError,
  };
};

// Hook to check what the principal may do.
//
// The role of the session is not consulted: the service discloses none, so
// the role of the console is `unknown` and a browser cannot turn it into
// a privilege. What the console knows about the administrative surface is
// the answer the service gave to the question it asked.
export const usePermissions = () => {
  const user = useAuthStore(state => state.user);
  const administrativeCapability = useAuthStore(
    state => state.administrativeCapability
  );

  const canAdminister = (): boolean => administrativeCapability === 'granted';

  return {
    canAdminister,
    administrativeCapability,
    userRole: user?.role,
  };
};
