/**
 * The gate of a surface a deployment may not offer.
 *
 * The console asks the service what it declares (`GET
 * /api/v1/capabilities`, already consumed by the capability
 * explorer) and mounts the page only when the deployment declares
 * the feature. A feature the deployment does not declare is not
 * reachable as a page —not by a link, and not by typing the address—
 * and the person is told so where they stand, with the way back to
 * the overview.
 *
 * Doubt is not a verdict: while the answer is in flight the gate
 * waits, and when the answer cannot be read it mounts the page as
 * before, whose own honest notice carries the moment. The console
 * never breaks because the capabilities call did.
 */

import type { ReactNode } from 'react';
import { Link } from 'react-router-dom';

import { Spinner } from '@/components/ui/Spinner';
import { useDeploymentFeature } from '../hooks/useConsole';
import type { DeploymentFeature } from '../lib/deploymentFeatures';

const FEATURE_LABELS: Record<DeploymentFeature, string> = {
  tokenManagement: 'API token management',
  profileManagement: 'Profile management',
  userManagement: 'User management',
  investigations: 'Artifact investigations',
  trustedPublishers: 'Trusted publishers',
};

interface CapabilityRequiredProps {
  feature: DeploymentFeature;
  children: ReactNode;
}

export const CapabilityRequired = ({
  feature,
  children,
}: CapabilityRequiredProps) => {
  const availability = useDeploymentFeature(feature);

  if (availability === 'pending') {
    return (
      <div className="flex items-center justify-center p-8" role="status">
        <Spinner />
        <span className="ml-2 text-sm text-[var(--hodei-text-muted)]">
          Checking what this deployment offers…
        </span>
      </div>
    );
  }

  if (availability === 'unavailable') {
    return (
      <div
        role="alert"
        data-testid="capability-unavailable"
        data-feature={feature}
        className="mx-auto my-12 max-w-md rounded-lg border border-[var(--hodei-border)] bg-[var(--hodei-surface)] p-6 text-center"
      >
        <h1 className="text-lg font-semibold text-[var(--hodei-text)]">
          {FEATURE_LABELS[feature]} is not available in this deployment
        </h1>
        <p className="mt-2 text-sm text-[var(--hodei-text-muted)]">
          This deployment does not declare this feature, so there is no page for
          it here. Your session stays open.
        </p>
        <Link
          to="/"
          className="mt-4 inline-block rounded-md border border-[var(--hodei-border)] px-3 py-1.5 text-sm font-medium text-[var(--hodei-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)]"
        >
          Go to the overview
        </Link>
      </div>
    );
  }

  // Declared, or not knowable right now: the page mounts as it did
  // before this gate existed.
  return <>{children}</>;
};
