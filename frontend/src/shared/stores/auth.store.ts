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
 * Identity storage contract (HSP-337): bearer tokens and session credentials
 * are kept strictly in memory by default so long-lived credentials are never
 * persisted in `localStorage`. Calling this on store initialization, login,
 * and logout removes stale entries written by earlier builds.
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
 * Creates a strictly in-memory auth store (no `localStorage` persistence).
 */
export const createAuthStore = () => {
  purgeLegacyPersistedAuthStorage();

  return create<AuthState>()((set, get) => ({
    // Initial state — strictly in memory, never hydrated from localStorage.
    user: null,
    token: null,
    isAuthenticated: false,
    sessionEpoch: 0,
    administrativeCapability: 'unknown',
    isLoading: false,
    error: null,

    // Actions
    login: (user, token) => {
      purgeLegacyPersistedAuthStorage();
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
