import { useEffect, type ReactNode } from 'react';
import { Navigate, useLocation } from 'react-router-dom';
import {
  rememberReturnTo,
  useAuth,
  useAuthStore,
} from '@/shared/stores/auth.store';
import { Badge } from '@/components/ui/Badge';
import { Spinner } from '@/components/ui/Spinner';
import { useCapabilities } from '@/features/console/hooks/useConsole';
import { deploymentFeatureAvailability } from '@/features/console/lib/deploymentFeatures';
import { ADMIN_DESTINATIONS } from '@/pages/admin/adminDestinations';

interface ProtectedRouteProps {
  children: ReactNode;
  requireAuth?: boolean;
}

export const ProtectedRoute = ({
  children,
  requireAuth = true,
}: ProtectedRouteProps) => {
  const { isAuthenticated, isLoading, user, token } = useAuth();
  const location = useLocation();
  const hasActiveSession = isAuthenticated && Boolean(token ?? user);

  // Show loading spinner while checking authentication
  if (isLoading) {
    return (
      <div className="min-h-screen flex items-center justify-center">
        <Spinner size="lg" />
      </div>
    );
  }

  // Redirect to login if authentication is required but user is not authenticated
  if (requireAuth && !hasActiveSession) {
    // Remember the destination in the tab storage as well: the navigation
    // state alone does not survive every way of reaching the sign-in page.
    rememberReturnTo(`${location.pathname}${location.search}${location.hash}`);
    return <Navigate to="/login" state={{ from: location }} replace />;
  }

  // Redirect away from login if user is already authenticated
  if (!requireAuth && hasActiveSession) {
    return <Navigate to="/" replace />;
  }

  return <>{children}</>;
};

// Convenience components for common protection patterns
export const AuthRequired = ({ children }: { children: ReactNode }) => (
  <ProtectedRoute requireAuth={true}>{children}</ProtectedRoute>
);

export const PublicOnly = ({ children }: { children: ReactNode }) => (
  <ProtectedRoute requireAuth={false}>{children}</ProtectedRoute>
);

/**
 * The refusal of the service, as the console shows it.
 *
 * A 403 is not the end of the session: the principal is signed in, and
 * only the administrative area is closed to it. Nothing here clears the
 * credential and nothing here sends the principal away.
 *
 * The refusal also enumerates the sections of the area it closes and
 * says what each one asks of its reader, so what is behind the gate
 * can be known without opening it. The list is the static one the
 * administration page itself declares (`ADMIN_DESTINATIONS`): section
 * names and their requirement, and no data of any account or principal.
 * The sections are named, not linked: every one of them would answer
 * with this same refusal. A section whose deployment feature this
 * installation does not declare is named with that fact instead of
 * the administrator badge: even an administrator could not use it
 * here, and saying otherwise would promise a management that cannot
 * happen.
 */
const AdministrativeDenied = () => {
  const capabilities = useCapabilities();
  const badgeOf = (feature: (typeof ADMIN_DESTINATIONS)[number]['feature']) =>
    feature !== undefined &&
    !capabilities.isPending &&
    !capabilities.error &&
    deploymentFeatureAvailability(capabilities.data, feature) === 'unavailable'
      ? 'Not available in this deployment'
      : 'Requires administrator';
  return (
    <div
      role="alert"
      data-testid="administrative-denied"
      className="mx-auto my-12 max-w-lg rounded-lg border border-red-200 bg-red-50 p-6 text-red-900"
    >
      <h1 className="text-center text-lg font-semibold">Access denied</h1>
      <p className="mt-2 text-center text-sm">
        The service refused this principal for the administrative surface (403).
        Your session stays open: only the administration area is closed to you.
      </p>
      <p className="mt-4 text-sm font-medium">
        The administration area requires an administrator role. Its sections
        are:
      </p>
      <ul className="mt-2 flex list-none flex-col gap-2">
        {ADMIN_DESTINATIONS.map(section => (
          <li
            key={section.to}
            className="flex flex-wrap items-center gap-2 text-sm"
            data-testid={`administrative-section-${section.title}`}
          >
            <span className="font-medium">{section.title}</span>
            <span>{section.description}</span>
            <Badge variant="warning">{badgeOf(section.feature)}</Badge>
          </li>
        ))}
      </ul>
    </div>
  );
};

/**
 * The absence of an answer, as the console shows it.
 *
 * The service did not say that the principal may not administer, and it did
 * not say that it may: it did not answer. The console does not fill the
 * gap with a permission, and it does not call the absence a refusal
 * either.
 */
const AdministrativeUndetermined = ({ onRetry }: { onRetry: () => void }) => (
  <div
    role="alert"
    data-testid="administrative-undetermined"
    className="mx-auto my-12 max-w-md rounded-lg border border-amber-200 bg-amber-50 p-6 text-center text-amber-900"
  >
    <h1 className="text-lg font-semibold">
      The administrative surface could not be checked
    </h1>
    <p className="mt-2 text-sm">
      The service did not answer whether this principal may administer, so the
      console does not assume that it may. Your session stays open.
    </p>
    <button
      type="button"
      onClick={onRetry}
      className="mt-4 rounded-md border border-amber-300 px-3 py-1.5 text-sm font-medium"
    >
      Try again
    </button>
  </div>
);

/**
 * The gate of the administrative surface.
 *
 * The console asks the service what the principal may do and shows the
 * administrative area only when the service admitted it. A valid
 * credential is not a permission: the gate opens for the principal the
 * service admits, and it closes for everybody else, with the reason the
 * service gave.
 */
export const AdministrativeRequired = ({
  children,
}: {
  children: ReactNode;
}) => {
  const { isAuthenticated, isLoading, user, token } = useAuth();
  const location = useLocation();
  const hasActiveSession = isAuthenticated && Boolean(token ?? user);
  const capability = useAuthStore(state => state.administrativeCapability);
  const probe = useAuthStore(state => state.probeAdministrativeCapability);

  useEffect(() => {
    if (!hasActiveSession) return;
    if (capability !== 'unknown') return;
    void probe();
  }, [capability, hasActiveSession, probe]);

  if (isLoading) {
    return (
      <div className="min-h-screen flex items-center justify-center">
        <Spinner size="lg" />
      </div>
    );
  }

  if (!hasActiveSession) {
    rememberReturnTo(`${location.pathname}${location.search}${location.hash}`);
    return <Navigate to="/login" state={{ from: location }} replace />;
  }

  if (capability === 'granted') {
    return <>{children}</>;
  }

  if (capability === 'denied') {
    return <AdministrativeDenied />;
  }

  if (capability === 'undetermined') {
    return <AdministrativeUndetermined onRetry={() => void probe()} />;
  }

  // The service has not answered yet: the question is in flight.
  return (
    <div className="min-h-screen flex items-center justify-center">
      <Spinner size="lg" />
    </div>
  );
};

// Hook version for programmatic access control
export const useRouteGuard = () => {
  const { isAuthenticated, isLoading, user } = useAuth();
  const capability = useAuthStore(state => state.administrativeCapability);

  return {
    isAuthenticated,
    isLoading,
    user,
    capability,
    canAdminister: capability === 'granted',
  };
};
