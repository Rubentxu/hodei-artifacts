import type {
  AxiosInstance,
  AxiosRequestConfig,
  AxiosResponse,
  GenericAbortSignal,
  InternalAxiosRequestConfig,
} from 'axios';
import axios from 'axios';
import { apiBaseUrl } from '@/shared/lib/runtimeConfig';
import { useAuthStore } from '@/shared/stores/auth.store';
import type { ApiError } from '@/shared/types';

// The address of the API is the one the service wrote into the document
// that opened the console. It is not compiled here: a build that carried
// an address would only be valid on the machine that built it.
const BASE_URL = apiBaseUrl();

type SessionStampedRequestConfig = InternalAxiosRequestConfig & {
  _sessionEpoch?: number;
  _hadAuthToken?: boolean;
};

type RedirectHandler = (path: string) => void;

const defaultRedirectHandler: RedirectHandler = path => {
  if (typeof window !== 'undefined' && window.location.pathname !== path) {
    window.location.assign(path);
  }
};

let redirectHandler: RedirectHandler = defaultRedirectHandler;

/**
 * Overrides the navigation callback triggered when an active session receives
 * an HTTP 401. Intended for tests that verify redirects without triggering
 * jsdom navigation warnings.
 */
export const setApiRedirectHandler = (handler?: RedirectHandler): void => {
  redirectHandler = handler ?? defaultRedirectHandler;
};

let activeSessionEpoch = useAuthStore.getState().sessionEpoch;
let activeSessionController = new AbortController();
let lastHandledUnauthorizedEpoch: number | null = null;

useAuthStore.subscribe(nextState => {
  if (nextState.sessionEpoch !== activeSessionEpoch) {
    const previousController = activeSessionController;
    activeSessionEpoch = nextState.sessionEpoch;
    activeSessionController = new AbortController();
    previousController.abort(
      new axios.CanceledError('Session changed while request was in flight')
    );
  }
});

const mergeAbortSignals = (
  sessionSignal: AbortSignal,
  callerSignal?: GenericAbortSignal
): AbortSignal => {
  if (!callerSignal) {
    return sessionSignal;
  }

  if (
    callerSignal instanceof AbortSignal &&
    typeof AbortSignal !== 'undefined' &&
    typeof AbortSignal.any === 'function'
  ) {
    return AbortSignal.any([sessionSignal, callerSignal]);
  }

  const combined = new AbortController();
  const forwardAbort = () => {
    if (!combined.signal.aborted) {
      combined.abort();
    }
  };

  if (sessionSignal.aborted || callerSignal.aborted) {
    forwardAbort();
    return combined.signal;
  }

  sessionSignal.addEventListener('abort', forwardAbort, { once: true });
  if (typeof callerSignal.addEventListener === 'function') {
    callerSignal.addEventListener('abort', forwardAbort);
  }

  return combined.signal;
};

// Create axios instance
const apiClient: AxiosInstance = axios.create({
  baseURL: BASE_URL,
  timeout: 30000,
  headers: {
    'Content-Type': 'application/json',
  },
});

// Request interceptor to add auth token and stamp the active session epoch
apiClient.interceptors.request.use(
  (config: InternalAxiosRequestConfig): InternalAxiosRequestConfig => {
    const stamped = config as SessionStampedRequestConfig;
    const { token, sessionEpoch } = useAuthStore.getState();

    stamped._sessionEpoch = sessionEpoch;
    stamped._hadAuthToken = Boolean(token);
    stamped.signal = mergeAbortSignals(
      activeSessionController.signal,
      stamped.signal
    );

    if (token) {
      stamped.headers.Authorization = `Bearer ${token}`;
    }

    return stamped;
  },
  error => {
    return Promise.reject(error);
  }
);

// Response interceptor for session isolation and structured error handling
apiClient.interceptors.response.use(
  (response: AxiosResponse) => {
    const startEpoch = (response.config as SessionStampedRequestConfig)
      ._sessionEpoch;
    if (
      startEpoch !== undefined &&
      startEpoch !== useAuthStore.getState().sessionEpoch
    ) {
      return Promise.reject(
        new axios.CanceledError('Session changed while request was in flight')
      );
    }
    return response;
  },
  error => {
    const config = (error as { config?: SessionStampedRequestConfig } | null)
      ?.config;
    const startEpoch = config?._sessionEpoch;
    const currentState = useAuthStore.getState();

    // Ignore late responses/errors from a previous session so a stale 401
    // from session A can never evict session B.
    if (startEpoch !== undefined && startEpoch !== currentState.sessionEpoch) {
      return Promise.reject(
        new axios.CanceledError('Session changed while request was in flight')
      );
    }

    if (axios.isCancel(error)) {
      return Promise.reject(error);
    }

    // Handle network errors
    if (!error?.response) {
      const networkError: ApiError = {
        message: 'Network error. Please check your connection.',
        code: 'NETWORK_ERROR',
      };
      return Promise.reject(networkError);
    }

    const { status, data } = error.response;
    const legacyMessage =
      data !== null &&
      typeof data === 'object' &&
      !Array.isArray(data) &&
      typeof data.error === 'string'
        ? data.error
        : undefined;

    // Handle specific HTTP status codes
    switch (status) {
      case 401: {
        const hadAuthenticatedSession =
          currentState.isAuthenticated || Boolean(config?._hadAuthToken);
        const epochToHandle = startEpoch ?? currentState.sessionEpoch;

        if (
          hadAuthenticatedSession &&
          lastHandledUnauthorizedEpoch !== epochToHandle
        ) {
          lastHandledUnauthorizedEpoch = epochToHandle;
          useAuthStore.getState().logout();
          redirectHandler('/login');
        }

        const unauthorizedError: ApiError = {
          status: 401,
          message: data?.message ?? legacyMessage ?? 'Authentication required.',
          code: data?.code ?? 'UNAUTHORIZED',
          details: data?.details,
        };
        return Promise.reject(unauthorizedError);
      }

      case 403: {
        // Reject with a typed ApiError; never navigate to a non-existent /unauthorized route
        const forbiddenError: ApiError = {
          status: 403,
          message:
            data?.message ??
            legacyMessage ??
            'You do not have permission to perform this action.',
          code: data?.code ?? 'FORBIDDEN',
          details: data?.details,
        };
        return Promise.reject(forbiddenError);
      }

      case 404: {
        const notFoundError: ApiError = {
          status: 404,
          message:
            data?.message ??
            legacyMessage ??
            'The requested resource was not found.',
          code: data?.code ?? 'NOT_FOUND',
          details: data?.details,
        };
        return Promise.reject(notFoundError);
      }

      case 429: {
        const rateLimitError: ApiError = {
          status: 429,
          message:
            data?.message ??
            legacyMessage ??
            'Too many requests. Please try again later.',
          code: 'RATE_LIMITED',
          details: data?.details,
        };
        return Promise.reject(rateLimitError);
      }

      default: {
        if (typeof status === 'number' && status >= 500) {
          const serverError: ApiError = {
            status,
            message:
              data?.message ??
              legacyMessage ??
              'A server error occurred. Please try again later.',
            code: data?.code ?? 'SERVER_ERROR',
            details: data?.details,
          };
          return Promise.reject(serverError);
        }

        const genericError: ApiError = {
          status,
          message:
            data?.message ?? legacyMessage ?? 'An unexpected error occurred.',
          code: data?.code ?? 'UNKNOWN_ERROR',
          details: data?.details,
        };
        return Promise.reject(genericError);
      }
    }
  }
);

// API service methods
export const apiService = {
  // GET request
  get: <T>(url: string, config?: AxiosRequestConfig): Promise<T> => {
    return apiClient.get(url, config).then(response => response.data);
  },

  // POST request
  post: <T>(
    url: string,
    data?: any,
    config?: AxiosRequestConfig
  ): Promise<T> => {
    return apiClient.post(url, data, config).then(response => response.data);
  },

  // PUT request
  put: <T>(
    url: string,
    data?: any,
    config?: AxiosRequestConfig
  ): Promise<T> => {
    return apiClient.put(url, data, config).then(response => response.data);
  },

  // PATCH request
  patch: <T>(
    url: string,
    data?: any,
    config?: AxiosRequestConfig
  ): Promise<T> => {
    return apiClient.patch(url, data, config).then(response => response.data);
  },

  // DELETE request
  delete: <T>(url: string, config?: AxiosRequestConfig): Promise<T> => {
    return apiClient.delete(url, config).then(response => response.data);
  },

  // Upload file with progress
  upload: <T>(
    url: string,
    file: File,
    onProgress?: (progress: number) => void,
    config?: AxiosRequestConfig
  ): Promise<T> => {
    const formData = new FormData();
    formData.append('file', file);

    return apiClient
      .post(url, formData, {
        ...config,
        headers: {
          'Content-Type': 'multipart/form-data',
        },
        onUploadProgress: progressEvent => {
          if (onProgress && progressEvent.total) {
            const progress = Math.round(
              (progressEvent.loaded * 100) / progressEvent.total
            );
            onProgress(progress);
          }
        },
      })
      .then(response => response.data);
  },

  // Download file
  download: (url: string, filename?: string): Promise<void> => {
    return apiClient
      .get(url, {
        responseType: 'blob',
      })
      .then(response => {
        const blob = new Blob([response.data]);
        const downloadUrl = window.URL.createObjectURL(blob);
        const link = document.createElement('a');
        link.href = downloadUrl;
        link.download = filename || 'download';
        document.body.appendChild(link);
        link.click();
        link.remove();
        window.URL.revokeObjectURL(downloadUrl);
      });
  },
};

// Export the raw axios instance for advanced usage
export { apiClient };

export default apiService;
